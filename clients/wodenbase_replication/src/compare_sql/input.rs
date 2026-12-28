use super::*;
use policy::QueryInfo;
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
};

const MAX_RECORDS: usize = 50_000;
const MAX_TEXT: usize = 64 * 1024 * 1024;

pub struct Sample {
    pub sql: String,
    pub info: QueryInfo,
    pub location: Value,
    pub count: u64,
    pub total_ps: Option<u128>,
    max_ps: Option<u128>,
    pub id: String,
    pub group_count: u128,
    pub group_ps: Option<u128>,
    pub variants: usize,
    pub reason: &'static str,
}
#[derive(Default, Serialize)]
pub struct Inventory {
    pub records: usize,
    pub observed: u128,
    pub eligible: u128,
    pub templates: usize,
    pub distinct: usize,
    pub skipped: BTreeMap<&'static str, u128>,
    pub skipped_examples: Vec<Value>,
    pub historical_ps: Option<u128>,
    pub details: Value,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    retained: usize,
    #[serde(skip)]
    samples: Vec<Sample>,
    #[serde(skip)]
    seen: HashMap<[u8; 32], usize>,
}
pub(super) struct Event<'a> {
    pub(super) text: &'a str,
    pub(super) location: Value,
    pub(super) count: u64,
    pub(super) total: Option<u128>,
    pub(super) max: Option<u128>,
    pub(super) reject: Option<&'static str>,
}
impl Inventory {
    pub(super) fn add(&mut self, task: &Task, e: Event<'_>) -> Result<()> {
        self.records += 1;
        self.bytes += e.text.len();
        ensure!(
            self.records <= MAX_RECORDS && self.bytes <= MAX_TEXT,
            "collection limit exceeded; narrow the input"
        );
        self.observed += e.count as u128;
        self.historical_ps = if self.records == 1 {
            e.total
        } else {
            self.historical_ps
                .zip(e.total)
                .and_then(|(a, b)| a.checked_add(b))
        };
        // Coalesce identical historical events before invoking the parser.
        let combine = task.source != Source::File && !task.digest();
        let mut key = None;
        let missing_schema = e.reject == Some("UNKNOWN_SCHEMA");
        let checked =
            match e.reject.filter(|_| !missing_schema) {
                Some(reason) => Err(reason),
                None => match policy::one(e.text) {
                    Ok(sql) => {
                        if combine {
                            let id = *blake3::hash(sql.as_bytes()).as_bytes();
                            if let Some(&i) = self.seen.get(&id).filter(|&&i| {
                                !missing_schema || self.samples[i].info.fully_qualified
                            }) {
                                let sample = &mut self.samples[i];
                                ensure!(sample.sql == sql, "sample identity collision");
                                self.eligible += e.count as u128;
                                sample.count += e.count;
                                sample.total_ps = sample.total_ps.zip(e.total).map(|(a, b)| a + b);
                                sample.max_ps = sample.max_ps.zip(e.max).map(|(a, b)| a.max(b));
                                return Ok(());
                            }
                            key = Some(id);
                        }
                        policy::check(sql, &task.db).and_then(|info| {
                            if missing_schema && !info.fully_qualified {
                                Err("UNKNOWN_SCHEMA")
                            } else {
                                Ok((sql, info))
                            }
                        })
                    }
                    Err(reason) => Err(reason),
                },
            };
        let (sql, mut info) = match checked {
            Ok(x) => x,
            Err("CLIENT_DIRECTIVE" | "COMPOUND_DDL") if task.source == Source::File => bail!(
                "unsupported SQL client directive at record {}",
                self.records
            ),
            Err(reason) => {
                *self.skipped.entry(reason).or_default() += e.count as u128;
                if self.skipped_examples.len() < 100 {
                    self.skipped_examples
                        .push(json!({"reason":reason,"location":e.location}));
                }
                return Ok(());
            }
        };
        self.eligible += e.count as u128;
        if task.source == Source::File {
            ensure!(
                self.samples.len() < 100,
                "more than 100 eligible queries in file"
            )
        } else if task.digest() {
            // Each PFS summary row is already one distinct server digest bucket.
            info.template = *blake3::hash(
                e.location["digest"]
                    .as_str()
                    .context("missing digest")?
                    .as_bytes(),
            )
            .as_bytes();
        } else if let Some(id) = key {
            self.seen.insert(id, self.samples.len());
        }
        // Charge text, identifiers, per-record JSON and grouping/index overhead.
        // Reserve the other half of the 256 MiB budget for parsing and I/O.
        self.retained += sql.len()
            + 2048
            + info.tables.iter().map(|t| t.len() + 128).sum::<usize>()
            + info
                .pagination
                .iter()
                .map(|(t, cols)| t.len() + cols.iter().map(|c| c.len() + 64).sum::<usize>())
                .sum::<usize>();
        ensure!(
            self.retained <= 128 * 1024 * 1024,
            "collection memory budget exceeded"
        );
        self.samples.push(Sample {
            sql: sql.to_owned(),
            info,
            location: e.location,
            count: e.count,
            total_ps: e.total,
            max_ps: e.max,
            id: String::new(),
            group_count: 0,
            group_ps: None,
            variants: 0,
            reason: "file",
        });
        Ok(())
    }

    pub(super) fn select(&mut self, task: &Task) -> Result<Vec<Sample>> {
        let all = std::mem::take(&mut self.samples);
        let mut groups = BTreeMap::<_, Vec<Sample>>::new();
        self.distinct = all.len();
        for (i, s) in all.into_iter().enumerate() {
            let key = if task.source == Source::File {
                let mut k = [0; 32];
                k[..8].copy_from_slice(&(i as u64).to_be_bytes());
                k
            } else {
                s.info.template
            };
            groups.entry(key).or_default().push(s);
        }
        self.templates = groups.len();
        let mut ranked = Vec::new();
        for (key, items) in groups {
            let cost = if task.source == Source::File {
                0
            } else {
                match task.limits.rank {
                    Rank::Count => items.iter().map(|x| x.count as u128).sum(),
                    Rank::MaxTime => items
                        .iter()
                        .map(|x| x.max_ps)
                        .collect::<Option<Vec<_>>>()
                        .and_then(|v| v.into_iter().max())
                        .context("missing timers; use --rank count")?,
                    Rank::TotalTime => items
                        .iter()
                        .map(|x| x.total_ps)
                        .sum::<Option<u128>>()
                        .context("missing timers; use --rank count")?,
                }
            };
            ranked.push((std::cmp::Reverse(cost), key, items));
        }
        ranked.sort_unstable_by_key(|(cost, key, _)| (*cost, *key));
        let mut selected = Vec::new();
        let file = task.source == Source::File;
        for (g, (_, _, mut group)) in ranked
            .into_iter()
            .take(if file { 100 } else { task.limits.top })
            .enumerate()
        {
            let group_count = group.iter().map(|s| s.count as u128).sum();
            let group_ps = group.iter().map(|s| s.total_ps).sum();
            let variants = group.len();
            group.sort_by_cached_key(|s| seeded(task.limits.seed, s.sql.as_bytes()));
            let mut chosen = Vec::new();
            if !file {
                let i = group
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, s)| s.count)
                    .unwrap()
                    .0;
                let mut first = group.remove(i);
                first.reason = if task.digest() {
                    "digest_sample"
                } else {
                    "most_frequent"
                };
                chosen.push(first);
                if !group.is_empty() && task.limits.samples_per_template > 1 {
                    let i = group
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, s)| s.max_ps)
                        .unwrap()
                        .0;
                    let mut slow = group.remove(i);
                    slow.reason = if slow.max_ps.is_some() {
                        "slowest_remaining"
                    } else {
                        "seeded"
                    };
                    chosen.push(slow);
                }
                for s in &mut group {
                    s.reason = "seeded"
                }
            }
            for (j, mut s) in chosen
                .into_iter()
                .chain(group)
                .take(task.limits.samples_per_template)
                .enumerate()
            {
                s.group_count = group_count;
                s.group_ps = group_ps;
                s.variants = variants;
                s.id = format!("Q{:03}-P{:02}", g + 1, j + 1);
                selected.push(s);
            }
        }
        ensure!(
            selected.len() <= 100,
            "more than 100 samples; reduce --top or --samples-per-template"
        );
        Ok(selected)
    }
}

pub fn collect(task: &Task, inv: &mut Inventory, watch: &Watch) -> Result<Vec<Sample>> {
    match task.source {
        Source::File | Source::SlowFile => {
            let path = task
                .args
                .sql_file
                .as_ref()
                .or(task.args.slow_log_file.as_ref())
                .unwrap();
            let meta = path.metadata()?;
            ensure!(
                meta.is_file() && meta.len() <= 256 * 1024 * 1024,
                "expected regular file up to 256 MiB"
            );
            let file = File::open(path)?;
            if task.source == Source::File {
                use std::io::Read;
                ensure!(meta.len() <= MAX_TEXT as u64, "SQL text exceeds 64 MiB");
                let mut data = String::new();
                file.take(meta.len() + 1).read_to_string(&mut data)?;
                ensure!(
                    data.len() as u64 == meta.len(),
                    "file changed while reading"
                );
                let mut line = 1;
                policy::split(data.trim_start_matches('\u{feff}'), |_, raw| {
                    watch.check()?;
                    let start = line
                        + raw[..raw.len() - raw.trim_start().len()]
                            .matches('\n')
                            .count();
                    line += raw.matches('\n').count();
                    let s = raw.trim();
                    if !s.is_empty() {
                        ensure!(
                            !s.starts_with('\\'),
                            "unsupported client command at line {start}"
                        );
                        inv.add(task,Event{
                            text:s,
                            location:json!({"line_start":start,"line_end":start+s.matches('\n').count()}),
                            count:1,total:None,max:None,reject:None,
                        })?;
                    }
                    Ok(())
                })?;
            } else {
                slow_file(task, inv, BufReader::new(file), watch)?;
            }
            let end = path.metadata()?;
            ensure!(
                end.len() == meta.len() && end.modified()? == meta.modified()?,
                "file changed during collection"
            );
        }
        _ => super::online::read(task, inv, watch)?,
    }
    inv.select(task)
}

pub(super) fn ps(s: &str) -> Result<u128> {
    let (sec, frac) = s.split_once('.').unwrap_or((s, ""));
    ensure!(
        frac.len() <= 12 && frac.bytes().all(|b| b.is_ascii_digit()),
        "invalid fractional time"
    );
    Ok(sec.parse::<u64>()? as u128 * 1_000_000_000_000
        + if frac.is_empty() {
            0
        } else {
            frac.parse::<u128>()? * 10u128.pow(12 - frac.len() as u32)
        })
}
fn slow_file(
    task: &Task,
    inv: &mut Inventory,
    mut file: impl BufRead,
    watch: &Watch,
) -> Result<()> {
    use std::io::Read;
    let mut record = String::new();
    let mut db = None;
    let mut offset = 0;
    let mut pos = 0;
    let mut line = String::new();
    loop {
        watch.check()?;
        line.clear();
        let n = (&mut file)
            .take((policy::MAX_SQL + 4096) as u64)
            .read_line(&mut line)?;
        if n == 0 {
            break;
        }
        ensure!(
            n < policy::MAX_SQL + 4096 && pos + n <= 256 * 1024 * 1024,
            "slow log size limit"
        );
        let header = line.starts_with("# Time:");
        let restart = line.contains("Version:") && line.trim_end().ends_with("started with:");
        if header || restart {
            if !record.is_empty() {
                slow_record(task, inv, &record, offset, &mut db)?;
                record.clear();
            }
            offset = pos;
            if restart {
                db = None
            }
        }
        if header || !record.is_empty() {
            ensure!(
                record.len() + n <= policy::MAX_SQL + 4096,
                "oversized slow log record"
            );
            record.push_str(&line);
        } else {
            ensure!(
                restart
                    || line.starts_with("Tcp port:")
                    || line.starts_with("Time ")
                    || line.trim().is_empty(),
                "incomplete slow log at byte {pos}"
            );
        }
        pos += n;
    }
    if !record.is_empty() {
        slow_record(task, inv, &record, offset, &mut db)?
    }
    Ok(())
}

fn slow_record(
    task: &Task,
    inv: &mut Inventory,
    record: &str,
    offset: usize,
    db: &mut Option<String>,
) -> Result<()> {
    let mut lines = record.split_inclusive('\n');
    let time = lines
        .next()
        .unwrap()
        .trim_start_matches("# Time:")
        .trim()
        .parse::<DateTime<Utc>>()
        .context("invalid slow log timestamp")?;
    ensure!(
        lines.next().is_some_and(|l| l.starts_with("# User@Host:")),
        "invalid slow log header at {offset}"
    );
    let fields = lines.next().context("missing slow log timing")?;
    ensure!(
        fields.starts_with("# Query_time:"),
        "invalid slow log timing at {offset}"
    );
    let field = |name: &str| {
        fields
            .split_once(name)
            .and_then(|(_, s)| s.split_whitespace().next())
            .context("missing slow log field")
    };
    let total = ps(field("Query_time:")?)?;
    let rows = field("Rows_sent:")?.parse::<u64>()?;
    let examined = field("Rows_examined:")?.parse::<u64>()?;
    let lock = ps(field("Lock_time:")?)?;
    let mut prefix = lines.next().context("missing slow log body")?;
    if prefix.to_ascii_lowercase().starts_with("use ") {
        let name = prefix[4..]
            .trim()
            .strip_suffix(';')
            .context("invalid slow log schema")?;
        ensure!(!name.contains(';'), "ambiguous slow log schema");
        *db = Some(name.trim_matches('`').replace("``", "`"));
        prefix = lines.next().context("missing timestamp")?;
    }
    if prefix.starts_with("# administrator command:") {
        return Ok(());
    }
    let stamp = prefix
        .trim()
        .strip_prefix("SET timestamp=")
        .and_then(|x| x.strip_suffix(';'))
        .context("invalid slow log prefix")?;
    stamp.parse::<u64>()?;
    let body = &record[record.len() - lines.map(str::len).sum::<usize>()..];
    let sql = body.trim_end();
    if sql.starts_with("# administrator command:") && !sql.contains('\n') {
        return Ok(());
    }
    ensure!(
        sql.ends_with(';') && !matches!(policy::one(sql), Err("MULTI_STATEMENT" | "BAD_FRAMING")),
        "ambiguous or incomplete slow log at {offset}"
    );
    if db.as_ref().is_some_and(|s| s != &task.db)
        || task.args.since.is_some_and(|v| time < v)
        || task.args.until.is_some_and(|v| time >= v)
        || total < (task.args.min_ms.unwrap_or(0) as u128) * 1_000_000_000
    {
        return Ok(());
    }
    inv.add(
        task,
        Event {
            text: sql,
            location: json!({
                "offset":offset,"time":time,"rows_sent":rows,"rows_examined":examined,"lock_ps":lock
            }),
            count: 1,
            total: Some(total),
            max: Some(total),
            reject: db.is_none().then_some("UNKNOWN_SCHEMA"),
        },
    )
}
