use super::*;
use input::Sample;
use mysql::consts::ColumnFlags;
use session::{sanitized, Session};
use std::thread;

#[derive(Serialize, Default)]
pub struct Timing {
    pub ns: u64,
    pub first_ns: Option<u64>,
    metadata_ns: u64,
    pub rows: usize,
    pub bytes: usize,
    nulls: usize,
    columns: usize,
    warnings: u16,
    #[serde(skip)]
    metadata: [u8; 32],
    #[serde(skip)]
    digest: Option<[u8; 32]>,
}
#[derive(Serialize)]
pub struct Pair {
    pub source_first: bool,
    pub times: [Timing; 2],
}

fn ns(t: Instant) -> u64 {
    t.elapsed().as_nanos() as u64
}
fn read(c: &mut Conn, s: &Sample, validate: bool) -> Result<Timing, mysql::Error> {
    let mut hashes = Vec::new();
    let mut time = Timing::default();
    let start = Instant::now();
    let mut query = c.query_iter(&s.sql)?;
    time.metadata_ns = ns(start);
    query.enable_result_metadata();
    let mut meta = blake3::Hasher::new();
    time.columns = query.columns().as_ref().len();
    if time.columns == 0 {
        query.abort();
        return Err(mysql::DriverError::UnexpectedPacket.into());
    }
    for col in query.columns().as_ref() {
        meta.update(&(col.name_ref().len() as u64).to_le_bytes());
        meta.update(col.name_ref());
        meta.update(&[
            col.column_type() as u8,
            col.decimals(),
            col.flags().contains(ColumnFlags::UNSIGNED_FLAG) as u8,
        ]);
        meta.update(&col.character_set().to_le_bytes());
    }
    time.metadata = *meta.finalize().as_bytes();
    while let Some(row) = query.next() {
        let row = row?;
        if time.rows == 0 {
            time.first_ns = Some(ns(start))
        }
        time.rows += 1;
        let mut hash = validate.then(blake3::Hasher::new);
        for i in 0..time.columns {
            match row.as_ref(i) {
                Some(mysql::Value::NULL) => {
                    time.nulls += 1;
                    if let Some(h) = hash.as_mut() {
                        h.update(&[0]);
                    }
                }
                Some(mysql::Value::Bytes(v)) => {
                    time.bytes += v.len();
                    if let Some(h) = hash.as_mut() {
                        h.update(&[1]);
                        h.update(&(v.len() as u64).to_le_bytes());
                        h.update(v);
                    }
                }
                _ => {
                    query.abort();
                    return Err(mysql::DriverError::UnexpectedPacket.into());
                }
            }
        }
        if time.rows > 100_000 || time.bytes > 64 * 1024 * 1024 {
            query.abort();
            return Err(mysql::DriverError::PacketTooLarge.into());
        }
        if let Some(h) = hash {
            hashes.push(*h.finalize().as_bytes());
        }
    }
    time.ns = ns(start);
    if let Some(mut extra) = query.iter() {
        extra.abort();
        return Err(mysql::DriverError::UnexpectedPacket.into());
    }
    time.warnings = query
        .completed_result()
        .ok_or(mysql::DriverError::UnexpectedPacket)?
        .warnings();
    if validate {
        if !s.info.ordered {
            hashes.sort_unstable()
        }
        let mut digest = blake3::Hasher::new();
        for hash in hashes {
            digest.update(&hash);
        }
        time.digest = Some(*digest.finalize().as_bytes());
    }
    Ok(time)
}

const MODE: &str = "STRICT_TRANS_TABLES,ONLY_FULL_GROUP_BY,NO_ZERO_DATE,NO_ZERO_IN_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION";
fn init(c: &mut Conn, task: &Task, opts: &mysql::Opts) -> Result<Value> {
    let timeout = task.limits.timeout_ms;
    let initial: String = c
        .query_first("SELECT @@session.transaction_isolation")
        .map_err(sanitized)?
        .context("missing isolation")?;
    for sql in [
        format!("USE {}", ident(&task.db)),
        "SET NAMES utf8mb4 COLLATE utf8mb4_bin".into(),
        "SET SESSION time_zone='+00:00'".into(),
        format!("SET SESSION sql_mode='{MODE}'"),
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED".into(),
        format!("SET SESSION max_execution_time={timeout}"),
    ] {
        c.query_drop(sql).map_err(sanitized)?;
        ensure!(c.warnings() == 0, "session initialization warning");
    }
    type Settings = (String, String, String, String, String, u32, String, u8);
    let (version, mode, zone, collation, isolation, ms, charset, case): Settings = c
        .query_first(
            "SELECT VERSION(),@@session.sql_mode,@@session.time_zone,
            @@session.collation_connection,@@session.transaction_isolation,
            @@session.max_execution_time,@@session.character_set_client,@@lower_case_table_names",
        )
        .map_err(sanitized)?
        .context("missing session settings")?;
    let modes = |s: &str| {
        s.split(',')
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<_>>()
    };
    ensure!(
        modes(&mode) == modes(MODE)
            && zone == "+00:00"
            && collation == "utf8mb4_bin"
            && isolation == "READ-COMMITTED"
            && ms == timeout
            && charset == "utf8mb4",
        "session setting mismatch"
    );
    let t = Instant::now();
    c.query_drop("SELECT 1").map_err(sanitized)?;
    Ok(
        json!({"version":version,"initial_isolation":initial,"isolation":isolation,"sql_mode":mode,"time_zone":zone,"collation":collation,
        "charset":charset,"timeout_ms":ms,"lower_case_table_names":case,"tls":c.is_secure(),"verified":opts.get_ssl_opts().is_some_and(|s|!s.accept_invalid_certs()),"ping_ns":ns(t)}),
    )
}

fn catalog(c: &mut Conn, db: &str, s: &Sample, case: u64) -> Result<Option<&'static str>> {
    for table in &s.info.tables {
        let clause = format!("TABLE_SCHEMA={} AND TABLE_NAME={}", lit(db), lit(table));
        type Object = (String, String, String, Option<String>);
        let objects = format!(
            "SELECT TABLE_SCHEMA,TABLE_NAME,TABLE_TYPE,ENGINE
             FROM information_schema.tables WHERE {clause} LIMIT 2"
        );
        let names: Vec<Object> = c.query(objects).map_err(sanitized)?;
        let [(schema, name, kind, engine)] = names.as_slice() else {
            return Ok(Some("missing_or_ambiguous_table"));
        };
        let same = |a: &str, b: &str| a == b || case != 0 && a.eq_ignore_ascii_case(b);
        if !same(schema, db)
            || !same(name, table)
            || kind != "BASE TABLE"
            || !engine.as_deref().is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "innodb" | "myisam" | "memory" | "wodenbase" | "wb"
                )
            })
        {
            return Ok(Some("unsupported_table"));
        }
        for (_, columns) in s.info.pagination.iter().filter(|(t, _)| t == table) {
            let indexes = format!(
                "SELECT INDEX_NAME,COLUMN_NAME,NULLABLE
                 FROM information_schema.statistics WHERE {clause} AND NON_UNIQUE=0 LIMIT 1025"
            );
            let keys: Vec<(String, Option<String>, String)> =
                c.query(indexes).map_err(sanitized)?;
            let mut unique = BTreeMap::new();
            if keys.len() > 1024 {
                return Ok(Some("unstable_limit"));
            }
            for (index, col, nullable) in keys {
                *unique.entry(index).or_insert(true) &=
                    nullable.is_empty() && col.is_some_and(|v| columns.contains(&v.to_lowercase()));
            }
            if !unique.values().any(|ok| *ok) {
                return Ok(Some("unstable_limit"));
            }
        }
    }
    if s.info
        .pagination
        .iter()
        .any(|(t, _)| !s.info.tables.contains(t))
    {
        return Ok(Some("unstable_limit"));
    }
    Ok(None)
}

fn attempt(c: &mut Conn, s: &Sample, validate: bool) -> Result<Result<Timing, Value>> {
    c.query_drop("START TRANSACTION READ ONLY")
        .map_err(sanitized)
        .context("read-only transaction")?;
    let result = match read(c, s, validate) {
        Ok(t) if t.warnings != 0 => Err(json!({"kind":"warning","count":t.warnings})),
        Ok(t) => Ok(t),
        Err(mysql::Error::MySqlError(e)) => {
            Err(json!({"kind":"sql_error","code":e.code,"sqlstate":e.state}))
        }
        Err(mysql::Error::DriverError(mysql::DriverError::PacketTooLarge)) => {
            bail!("packet or result budget exceeded")
        }
        Err(e) => {
            c.abort();
            return Err(sanitized(e));
        }
    };
    c.query_drop("ROLLBACK")
        .map_err(sanitized)
        .context("rollback failed")?;
    Ok(result)
}

fn validate_pair(pair: &Pair, baseline: Option<&Pair>) -> Option<&'static str> {
    let [a, b] = &pair.times;
    if let Some(before) = baseline {
        for (t, prev) in pair.times.iter().zip(&before.times) {
            if t.metadata != prev.metadata
                || t.rows != prev.rows
                || t.bytes != prev.bytes
                || t.nulls != prev.nulls
                || (t.digest.is_some() && t.digest != prev.digest)
            {
                return Some("unstable");
            }
        }
    }
    if a.metadata != b.metadata {
        return Some("metadata_mismatch");
    }
    if a.rows != b.rows || a.bytes != b.bytes || a.nulls != b.nulls || a.digest != b.digest {
        return Some("result_mismatch");
    }
    None
}

#[derive(Default)]
struct State {
    before: Option<Pair>,
    pairs: Vec<Pair>,
    stopped: bool,
}

pub fn execute(
    task: &Task,
    samples: &[Sample],
    watch: &Watch,
    reports: &mut [Value],
    env: &mut Value,
) -> Result<()> {
    let l = &task.limits;
    let opts = [
        task.source_opts.as_ref().unwrap(),
        task.target_opts.as_ref().unwrap(),
    ];
    ensure!(
        opts[0].get_tcp_port() != opts[1].get_tcp_port()
            || opts[0].get_ip_or_hostname() != opts[1].get_ip_or_hostname(),
        "source and target are identical"
    );
    let requests = samples.len() * 2 * (l.runs + l.warmup + 2);
    ensure!(
        requests <= 10000
            && ((requests - 1) as u64) < (l.max_duration_s as u64) * (l.max_qps as u64),
        "request or duration budget exceeded"
    );
    eprintln!(
        "compare-sql: {} samples, up to {requests} candidate queries",
        samples.len()
    );
    let timeout = Duration::from_millis(l.timeout_ms as u64);
    let mut sessions = [
        Session::open(opts[0], timeout, watch).context("source connection")?,
        Session::open(opts[1], timeout, watch).context("target connection")?,
    ];
    let sides = ["source", "target"];
    let mut state: Vec<State> = (0..samples.len()).map(|_| State::default()).collect();
    for i in 0..2 {
        let side = sides[i];
        env[side] = sessions[i]
            .timed(watch, Duration::from_secs(30), |c| init(c, task, opts[i]))
            .context(side)?;
        let case = env[side]["lower_case_table_names"].as_u64().unwrap_or(0);
        for (j, s) in samples.iter().enumerate() {
            if let Some(reason) = sessions[i]
                .timed(watch, Duration::from_secs(30), |c| {
                    catalog(c, &task.db, s, case)
                })
                .context(side)?
            {
                reports[j]["verdict"] = json!("catalog_error");
                reports[j]["errors"][side] = json!(reason);
                state[j].stopped = true;
            }
        }
    }
    let mut next = Instant::now();
    let mut requests_sent = [0u64; 2];
    let interval = Duration::from_secs_f64(1.0 / l.max_qps as f64);
    for (phase, rounds, validate) in [
        ("validate_before", 1, true),
        ("warmup", l.warmup, false),
        ("measure", l.runs, false),
        ("validate_after", 1, true),
    ] {
        eprintln!("compare-sql: {phase}, {rounds} rounds");
        for round in 0..rounds {
            let mut order: Vec<_> = (0..samples.len()).filter(|&j| !state[j].stopped).collect();
            if order.is_empty() {
                break;
            }
            order
                .sort_by_cached_key(|&j| seeded(l.seed, format!("{phase}/{round}/{j}").as_bytes()));
            for j in order {
                let s = &samples[j];
                let st = &mut state[j];
                let r = &mut reports[j];
                let source_first =
                    (seeded(l.seed, s.id.as_bytes())[0] as usize + round).is_multiple_of(2);
                let mut pair = Pair {
                    source_first,
                    times: Default::default(),
                };
                let mut errors = json!({});
                for i in if source_first { [0, 1] } else { [1, 0] } {
                    while Instant::now() < next {
                        watch.check()?;
                        thread::sleep(
                            next.saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(10)),
                        )
                    }
                    next = Instant::now() + interval;
                    requests_sent[i] += 1;
                    let result = sessions[i]
                        .timed(watch, timeout, |c| attempt(c, s, validate))
                        .with_context(|| {
                            format!("{} {} {phase} round {}", s.id, sides[i], round + 1)
                        });
                    let result = match result {
                        Ok(value) => value,
                        Err(error) => {
                            r["verdict"] = json!("interrupted");
                            r["phase"] = json!(phase);
                            r["round"] = json!(round + 1);
                            r["side"] = json!(sides[i]);
                            r["raw_pairs"] = json!(st.pairs);
                            env["attempts"] = json!(requests_sent);
                            return Err(error);
                        }
                    };
                    match result {
                        Ok(t) => pair.times[i] = t,
                        Err(e) => errors[sides[i]] = e,
                    }
                }
                if !errors.as_object().unwrap().is_empty() {
                    r["errors"] = errors;
                    r["verdict"] = json!("execution_error");
                    st.stopped = true;
                } else if let Some(reason) = validate_pair(&pair, st.before.as_ref()) {
                    r["verdict"] = json!(reason);
                    r["failed_pair"] = json!(pair);
                    st.stopped = true;
                }
                if st.stopped {
                    r["phase"] = json!(phase);
                    r["round"] = json!(round + 1);
                    r["raw_pairs"] = json!(st.pairs);
                    continue;
                }
                match phase {
                    "validate_before" => {
                        r[phase] = json!(pair);
                        st.before = Some(pair);
                    }
                    "measure" => st.pairs.push(pair),
                    "validate_after" => {
                        r[phase] = json!(pair);
                        r["validation"] = json!("match");
                        r["pairs"] = json!(st.pairs.len());
                        r["raw_pairs"] = json!(st.pairs);
                        let metrics = stats::analyze(&st.pairs, l);
                        r.as_object_mut()
                            .unwrap()
                            .extend(metrics.as_object().unwrap().clone());
                    }
                    _ => {}
                }
            }
        }
    }
    env["attempts"] = json!(requests_sent);
    Ok(())
}

#[cfg(test)]
impl Timing {
    pub(super) fn sample(ns: u64) -> Self {
        Self {
            ns,
            ..Self::default()
        }
    }
}
