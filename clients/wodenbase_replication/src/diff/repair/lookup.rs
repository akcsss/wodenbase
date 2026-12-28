use super::*;
use mysql_common::io::ParseBuf;
use std::collections::HashMap;

#[derive(Debug)]
pub(super) struct Split;
impl std::fmt::Display for Split {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("repair batch needs subdivision")
    }
}
impl std::error::Error for Split {}

#[derive(Default)]
struct State {
    row: Option<Vec<u8>>,
    count: i64,
    addresses: Vec<u64>,
}

// A keyless row is its own identity. If its type tags changed, the reported
// identity can disappear from both sides while the same text is still extra.
// This secondary comparison may only reject a stale report, never select DML.
fn without_json_tags(t: &Table, mut id: Value) -> Value {
    for name in t.json_paths.keys() {
        if let Some(Value::String(s)) = id.get_mut(name) {
            if s.starts_with('!') {
                if let Some(end) = s.find('\n') {
                    s.drain(..=end);
                }
            }
        }
    }
    id
}

pub(super) struct Batch {
    pub plan: Arc<Plan>,
    events: Vec<Value>,
    ids: HashMap<Value, usize>,
    predicates: Vec<String>,
    source: Vec<State>,
    pending: Vec<usize>,
    delete_ids: Vec<u64>,
    pub changes: Counts,
}

// Multi-statement packets amortize TLS, protocol and scheduling costs
// without changing each statement's key, row count or diagnostics.
#[derive(Default)]
struct Packet {
    sql: String,
    count: usize,
}

impl Packet {
    fn push(&mut self, sql: String, emit: impl FnOnce(String, usize) -> Result<()>) -> Result<()> {
        if self.count == 128 || self.sql.len() + sql.len() > 512 * 1024 {
            self.flush(emit)?;
        }
        if self.count > 0 {
            self.sql.push(';');
        }
        self.sql.push_str(&sql);
        self.count += 1;
        Ok(())
    }
    fn flush(&mut self, emit: impl FnOnce(String, usize) -> Result<()>) -> Result<()> {
        if self.count == 0 {
            return Ok(());
        }
        let packet = std::mem::take(self);
        emit(packet.sql, packet.count)
    }
}

fn dml(c: &mut Conn, sql: String, count: usize) -> Result<()> {
    let mut result = c.query_iter(sql)?;
    result.enable_result_metadata();
    for _ in 0..count {
        let mut set = result.iter().context("missing repair statement result")?;
        ensure!(
            set.next().transpose()?.is_none(),
            "unexpected rows from repair DML"
        );
        drop(set);
        let ok = result
            .completed_result()
            .context("missing repair statement status")?;
        ensure!(
            ok.warnings() == 0 && ok.affected_rows() == 1,
            "repair DML warning or affected row count mismatch"
        );
    }
    ensure!(
        result.iter().is_none(),
        "unexpected repair statement result"
    );
    Ok(())
}

// Only catalog names are used as identifiers. Validate the numeric domain
// before emitting unquoted integer keys. Other values use the MySQL codec.
fn condition(col: &schema::Column, value: &Value) -> Result<String> {
    let value = if col.hex_input() {
        &value["hex"]
    } else if domain::numeric(col) {
        &value["ordinal_or_mask"]
    } else if col.spatial() {
        &value["srid_wkb"]
    } else {
        value
    };
    let s = value.as_str().context("invalid key value")?;
    let rhs = if domain::numeric(col)
        || matches!(
            col.base_type().to_ascii_lowercase().as_str(),
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint"
        ) {
        let n = s.parse::<i128>().context("invalid integer key")?;
        ensure!(
            (i64::MIN as i128..=u64::MAX as i128).contains(&n) && n.to_string() == s,
            "invalid integer key"
        );
        n.to_string()
    } else {
        mysql::Value::from(s).as_sql(false)
    };
    Ok(format!("{}={rhs}", col.projection()))
}

impl Batch {
    pub fn new(plan: Arc<Plan>, events: Vec<Value>) -> Result<Self> {
        let mut ids = HashMap::new();
        let mut predicates = vec![];
        let columns = plan.table.read_columns().collect::<Vec<_>>();
        for (i, event) in events.iter().enumerate() {
            let key = &event["key"];
            let id = if plan.key.is_empty() {
                ensure!(key.is_null(), "missing common key for {}", plan.table.name);
                ensure!(
                    !plan
                        .table
                        .read_columns()
                        .any(|col| col.name.eq_ignore_ascii_case("rowid"))
                        || event["kind"] != "EXTRA",
                    "a real ROWID column shadows the deletion address"
                );
                if event["kind"] == "MISSING" {
                    &event["source"]
                } else {
                    &event["target"]
                }
            } else {
                ensure!(
                    key.as_object().is_some_and(|k| k.len() == plan.key.len()),
                    "invalid key layout for {}",
                    plan.table.name
                );
                let fields = plan
                    .key
                    .iter()
                    .map(|&j| condition(columns[j], &key[&columns[j].name]))
                    .collect::<Result<Vec<_>>>()?;
                predicates.push(fields.join(" AND "));
                key
            };
            ensure!(
                ids.insert(id.clone(), i).is_none(),
                "duplicate repair identity in {}",
                plan.table.name
            );
        }
        Ok(Self {
            plan,
            events,
            ids,
            predicates,
            source: vec![],
            pending: vec![],
            delete_ids: vec![],
            changes: Counts::default(),
        })
    }

    // Lock separately when the projection needs expression evaluation.
    // Wodenbase locking reads can cast ENUM/SET display labels instead
    // of their native ordinals. Keep the ordinary diff projection intact.
    fn lock(&self, c: &mut Conn, predicate: &str) -> Result<bool> {
        let sql = format!(
            "SELECT 1 FROM {}.{} WHERE {predicate} FOR UPDATE",
            ident(&self.plan.target_db),
            ident(&self.plan.table.name)
        );
        let rows: Vec<u8> = c.query(sql)?;
        ensure!(
            c.warnings() == 0 && rows.len() <= 1,
            "ambiguous or invalid locking read"
        );
        Ok(!rows.is_empty())
    }

    fn read(
        &self,
        c: &mut Conn,
        source: bool,
        lock: bool,
        mut aliases: Option<&mut HashMap<Value, i64>>,
    ) -> Result<Vec<State>> {
        let mut states: Vec<State> = (0..self.events.len()).map(|_| State::default()).collect();
        let keyed = !self.plan.key.is_empty();
        let addresses =
            !keyed && !source && lock && self.events.iter().any(|e| e["kind"] == "EXTRA");
        let mut select = self.plan.select(source);
        if addresses {
            select.insert_str("SELECT ".len(), "ROWID,");
        }
        let lock_inline = lock && self.plan.table.native_digest();
        if keyed && lock && !lock_inline {
            for predicate in &self.predicates {
                self.lock(c, predicate)?;
            }
        }
        let mut decoder = data::Decoder::live(&self.plan.table);
        let mut bytes = 0;
        let mut scan = |sql: String, sets: usize| -> Result<()> {
            let mut result = c.query_iter(sql)?;
            result.enable_result_metadata();
            for _ in 0..sets {
                if result.columns().as_ref().is_empty() {
                    result.next().transpose()?;
                    bail!("missing repair result set");
                }
                while let Some(row) = result.next_text_packet(|packet| -> Result<()> {
                    let mut buf = ParseBuf(packet);
                    let address = if addresses {
                        let id = scan::field(&mut buf)?.context("missing physical row address")?;
                        Some(std::str::from_utf8(id)?.parse::<u64>()?)
                    } else {
                        None
                    };
                    decoder.consume(buf.0, &self.plan.table, None)?;
                    let canonical = decoder.canonical_row(buf.0);
                    let id = detail::lookup_id(&self.plan, canonical)?;
                    let Some(&idx) = self.ids.get(&id) else {
                        ensure!(
                            !keyed,
                            "key matched a different value under database collation"
                        );
                        if let Some(counts) = aliases.as_deref_mut() {
                            if let Some(delta) =
                                counts.get_mut(&without_json_tags(&self.plan.table, id))
                            {
                                *delta = delta
                                    .checked_add(if source { -1 } else { 1 })
                                    .context("multiplicity overflow")?;
                            }
                        }
                        return Ok(());
                    };
                    let state = &mut states[idx];
                    ensure!(
                        !keyed || state.count == 0,
                        "ambiguous key in {}",
                        self.plan.table.name
                    );
                    state.count = state
                        .count
                        .checked_add(1)
                        .context("multiplicity overflow")?;
                    if state.row.is_none() {
                        // A short MODIFIED event may represent a very wide
                        // row. Retry smaller blocks on this same connection.
                        bytes += canonical.len();
                        if bytes > 8 * 1024 * 1024
                            && self.events.len() > 1
                            && self.changes.total() == 0
                        {
                            return Err(Split.into());
                        }
                        state.row = Some(canonical.to_vec());
                    }
                    if let Some(address) = address {
                        let event = &self.events[idx];
                        if event["kind"] == "EXTRA"
                            && state.count as u64 <= event["count"].as_u64().unwrap_or(0)
                        {
                            state.addresses.push(address);
                        }
                    }
                    Ok(())
                }) {
                    row??;
                }
                ensure!(
                    result.completed_result().is_some_and(|r| r.warnings() == 0),
                    "warnings reading repair rows"
                );
            }
            ensure!(result.iter().is_none(), "unexpected repair result set");
            Ok(())
        };
        if keyed && source {
            // Bound MySQL round trips for sparse multi-key reports. Keep
            // individual equality lookups on Wodenbase for point locks.
            for group in self.predicates.chunks(128) {
                scan(format!("{select} WHERE {}", group.join(" OR ")), 1)?;
            }
        } else if keyed {
            let suffix = if lock_inline { " FOR UPDATE" } else { "" };
            let mut packet = Packet::default();
            for predicate in &self.predicates {
                packet.push(format!("{select} WHERE {predicate}{suffix}"), &mut scan)?;
            }
            packet.flush(scan)?;
        } else {
            // Scan a keyless table once for all represented values. Only
            // excess copies need physical addresses and individual locks.
            scan(select, 1)?;
        }
        Ok(states)
    }

    pub fn validate(
        &mut self,
        cfg: &Config,
        a: &mut Conn,
        b: &mut Conn,
        equal: &mut u64,
    ) -> Result<()> {
        let table = &self.plan.table;
        let mut aliases = (cfg.input.is_some()
            && self.plan.key.is_empty()
            && !table.json_paths.is_empty())
        .then(|| {
            self.events
                .iter()
                .filter(|event| event["kind"] == "EXTRA")
                .map(|event| (without_json_tags(table, event["target"].clone()), 0))
                .collect::<HashMap<_, _>>()
        });
        self.source = self.read(a, true, false, aliases.as_mut())?;
        let target = self.read(b, false, !cfg.dry_run, aliases.as_mut())?;
        for (i, (s, t)) in self.source.iter().zip(target).enumerate() {
            if s.count == t.count && s.row == t.row {
                if let Some(counts) = &aliases {
                    if s.count == 0 && self.events[i]["kind"] == "EXTRA" {
                        let text = without_json_tags(table, self.events[i]["target"].clone());
                        ensure!(
                            counts[&text] <= 0,
                            "stale JSON type for {} (entry {}); rerun diff",
                            table.name,
                            i + 1
                        );
                    }
                }
                *equal += 1;
                continue;
            }
            let delta = s.count - t.count;
            let event =
                detail::current_event(cfg, &self.plan, s.row.as_deref(), t.row.as_deref(), delta)?;
            ensure!(
                event.as_ref() == Some(&self.events[i]),
                "stale or invalid difference for {} (entry {}); rerun diff",
                self.plan.table.name,
                i + 1
            );
            self.pending.push(i);
            if delta > 0 {
                self.changes.insert += delta as u64;
            } else if delta < 0 {
                self.changes.delete += delta.unsigned_abs();
                if self.plan.key.is_empty() && !cfg.dry_run {
                    ensure!(
                        t.addresses.len() as u64 == delta.unsigned_abs(),
                        "missing excess row addresses"
                    );
                    for addr in t.addresses {
                        self.lock_copy(b, addr, t.row.as_deref().context("missing excess row")?)?;
                        self.delete_ids.push(addr);
                    }
                }
            } else {
                self.changes.update += 1;
            }
        }
        Ok(())
    }

    // Private transaction-local staging. Keep canonical rows binary to
    // avoid reformatting large values or trusting report payloads for DML.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&(&self.pending, &self.delete_ids))?;
        bytes.push(b'\n');
        for state in &self.source {
            bytes.extend(state.count.to_le_bytes());
            if let Some(row) = &state.row {
                bytes.extend((row.len() as u64).to_le_bytes());
                bytes.extend(row);
            }
        }
        Ok(bytes)
    }

    pub fn restore(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Read;
        let pos = bytes
            .iter()
            .position(|&b| b == b'\n')
            .context("incomplete repair stage")?;
        (self.pending, self.delete_ids) = serde_json::from_slice(&bytes[..pos])?;
        let mut input = &bytes[pos + 1..];
        let mut buf = [0u8; 8];
        for _ in &self.events {
            input.read_exact(&mut buf)?;
            let count = i64::from_le_bytes(buf);
            let row = if count == 0 {
                None
            } else {
                input.read_exact(&mut buf)?;
                let n = usize::try_from(u64::from_le_bytes(buf))?;
                let (row, tail) = input.split_at_checked(n).context("truncated repair row")?;
                input = tail;
                Some(row.to_vec())
            };
            self.source.push(State {
                count,
                row,
                ..Default::default()
            });
        }
        ensure!(input.is_empty(), "unexpected staged repair data");
        Ok(())
    }

    fn lock_copy(&self, c: &mut Conn, address: u64, before: &[u8]) -> Result<()> {
        let predicate = format!("ROWID={address}");
        ensure!(self.lock(c, &predicate)?, "keyless row disappeared");
        let sql = format!("{} WHERE {predicate}", self.plan.select(false));
        let mut decoder = data::Decoder::live(&self.plan.table);
        let mut result = c.query_iter(sql)?;
        result
            .next_text_packet(|packet| -> Result<()> {
                decoder.consume(packet, &self.plan.table, None)?;
                ensure!(
                    decoder.canonical_row(packet) == before,
                    "keyless row changed before lock"
                );
                Ok(())
            })
            .context("keyless row disappeared")???;
        ensure!(result.next().is_none(), "ambiguous physical address");
        drop(result);
        ensure!(c.warnings() == 0, "warnings locking keyless row");
        Ok(())
    }

    pub fn delete(&self, c: &mut Conn) -> Result<()> {
        if self.changes.delete == 0 {
            return Ok(());
        }
        c.query_drop(format!("USE {}", ident(&self.plan.target_db)))?;
        let prefix = format!("DELETE FROM {} WHERE ", ident(&self.plan.table.name));
        let mut packet = Packet::default();
        let mut execute = |sql, n| dml(c, sql, n);
        if self.plan.key.is_empty() {
            for address in &self.delete_ids {
                packet.push(format!("{prefix}ROWID={address}"), &mut execute)?;
            }
        } else {
            for &i in &self.pending {
                if self.events[i]["kind"] == "EXTRA" {
                    packet.push(format!("{prefix}{}", self.predicates[i]), &mut execute)?;
                }
            }
        }
        packet.flush(execute)
    }

    pub fn upsert(&self, c: &mut Conn) -> Result<()> {
        if self.changes.insert == 0 && self.changes.update == 0 {
            return Ok(());
        }
        c.query_drop(format!("USE {}", ident(&self.plan.target_db)))?;
        let t = &self.plan.table;
        let mut inserts = vec![];
        let mut packet = Packet::default();
        for &i in &self.pending {
            let event = &self.events[i];
            if event["kind"] == "EXTRA" {
                continue;
            }
            let values = detail::writable(
                t,
                self.source[i].row.as_deref().context("missing live row")?,
            )?;
            if event["kind"] == "MISSING" {
                inserts.push((
                    values,
                    event["count"].as_u64().context("invalid multiplicity")?,
                ));
            } else {
                if !t.json_paths.is_empty() {
                    packet.flush(|sql, n| dml(c, sql, n))?;
                }
                let changes = event["changes"].as_array().context("missing changes")?;
                if let Some(sql) = data::repair_update(
                    c,
                    t,
                    &self.plan.key,
                    &values,
                    &self.predicates[i],
                    |name| changes.iter().any(|change| change["column"] == name),
                )? {
                    packet.push(sql, |sql, n| dml(c, sql, n))?;
                }
            }
        }
        packet.flush(|sql, n| dml(c, sql, n))?;
        if !inserts.is_empty() {
            ensure!(
                data::repair_insert(c, t, &inserts)? == self.changes.insert,
                "insert count mismatch on {}",
                t.name
            );
        }
        Ok(())
    }

    pub fn verify(&self, target: &mut Conn) -> Result<()> {
        let after = self.read(target, false, false, None)?;
        ensure!(
            self.source
                .iter()
                .zip(after)
                .all(|(a, b)| a.count == b.count && a.row == b.row),
            "repair verification failed for {}.{}",
            self.plan.target_db,
            self.plan.table.name
        );
        Ok(())
    }
}

#[test]
fn integer_predicates_use_canonical_values() {
    let col = schema::Column {
        name: "id".into(),
        sql_type: "bigint unsigned".into(),
        binary: false,
        charset: None,
    };
    for bad in [
        "",
        "01",
        "1 OR 1",
        "1.0",
        "18446744073709551616",
        "-9223372036854775809",
    ] {
        assert!(condition(&col, &Value::from(bad)).is_err());
    }
    for key in [i64::MIN.to_string(), u64::MAX.to_string(), "0".into()] {
        assert_eq!(
            condition(&col, &Value::from(key.as_str())).unwrap(),
            format!("`id`={key}")
        );
    }
}
