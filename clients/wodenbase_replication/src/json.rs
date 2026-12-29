//! JSON text cannot distinguish DATE from a date-looking string or DECIMAL
//! from DOUBLE. Read the server's scalar types at candidate paths alongside
//! each row. This also works for duplicate rows and tables without keys.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use schema::Table;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum Projection {
    #[serde(rename = "per_row")]
    PerRow,
    #[serde(untagged)]
    Fixed(Vec<String>),
}

pub type Paths = BTreeMap<String, Projection>;
const GROUP: usize = 64;
// Bound the static projection, not the number of keys in a document.
// Switch individual columns to the correlated read before SQL grows large.
const INLINE_PATHS: usize = 128;
const INLINE_BYTES: usize = 64 * 1024;

fn candidate(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with("base64:type")
        || b.get(4) == Some(&b'-') && b.get(7) == Some(&b'-')
        || s.trim_start_matches('-')
            .as_bytes()
            .get(2..=3)
            .is_some_and(|p| p.contains(&b':'))
}

// Preserve number spelling (including decimal scale and signed zero).
// RawValue also keeps ordinary object keys out of serde's number encoding.
fn walk<'a>(
    v: &'a RawValue,
    path: &mut String,
    depth: usize,
    out: &mut String,
    leaf: &mut impl FnMut(&str, &'a str) -> Result<()>,
) -> Result<()> {
    ensure!(depth <= 100, "JSON exceeds supported nesting depth");
    let raw = v.get();
    let start = path.len();
    match raw.as_bytes()[0] {
        b'{' => {
            let fields: BTreeMap<String, &RawValue> = serde_json::from_str(raw)?;
            out.push('{');
            for (i, (name, child)) in fields.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let key = serde_json::to_string(&name)?;
                out.push_str(&key);
                out.push(':');
                path.push('.');
                path.push_str(&key);
                walk(child, path, depth + 1, out, leaf)?;
                path.truncate(start);
            }
            out.push('}');
        }
        b'[' => {
            let fields: Vec<&RawValue> = serde_json::from_str(raw)?;
            out.push('[');
            for (i, child) in fields.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                path.push_str(&format!("[{i}]"));
                walk(child, path, depth + 1, out, leaf)?;
                path.truncate(start);
            }
            out.push(']');
        }
        _ => {
            let ambiguous = if raw.starts_with('"') {
                let value: String = serde_json::from_str(raw)?;
                out.push_str(&serde_json::to_string(&value)?);
                candidate(&value)
            } else {
                out.push_str(raw);
                matches!(raw.as_bytes()[0], b'-' | b'0'..=b'9')
            };
            if ambiguous {
                leaf(path, raw)?;
            }
        }
    }
    Ok(())
}

fn canonical<'a>(
    raw: &'a [u8],
    mut visitor: impl FnMut(&str, &'a str) -> Result<()>,
) -> Result<String> {
    let json: &RawValue = serde_json::from_slice(raw)?;
    let mut out = String::with_capacity(raw.len());
    walk(json, &mut "$".to_owned(), 0, &mut out, &mut visitor)?;
    Ok(out)
}

#[derive(Default)]
struct Candidates {
    paths: BTreeSet<String>,
    bytes: usize,
    per_row: bool,
}

impl Candidates {
    fn observe(&mut self, raw: &[u8], total: &mut usize) -> Result<()> {
        if self.per_row {
            return Ok(());
        }
        canonical(raw, |key, _| {
            if !self.per_row && !self.paths.contains(key) {
                if *total + key.len() > INLINE_BYTES || self.paths.len() >= INLINE_PATHS {
                    *total -= self.bytes;
                    self.paths.clear();
                    self.per_row = true;
                } else {
                    self.bytes += key.len();
                    *total += key.len();
                    self.paths.insert(key.to_owned());
                }
            }
            Ok(())
        })?;
        Ok(())
    }
    fn finish(self) -> Projection {
        if self.per_row {
            Projection::PerRow
        } else {
            Projection::Fixed(self.paths.into_iter().collect())
        }
    }
}

pub fn discover(c: &mut Conn, t: &Table) -> Result<Paths> {
    discover_paths(t, [(c, t.name.as_str())])
}

// Live comparisons use one bounded candidate set across both catalogs.
// A target-only path can distinguish otherwise identical JSON text.
pub fn discover_live(a: &mut Conn, b: &mut Conn, t: &Table, target: &str) -> Result<Paths> {
    discover_paths(t, [(a, t.name.as_str()), (b, target)])
}

fn discover_paths<'a>(
    t: &Table,
    endpoints: impl IntoIterator<Item = (&'a mut Conn, &'a str)>,
) -> Result<Paths> {
    let cols: Vec<_> = t.read_columns().filter(|c| c.json()).collect();
    if cols.is_empty() {
        return Ok(Paths::new());
    }
    let fields = cols
        .iter()
        .map(|c| ident(&c.name))
        .collect::<Vec<_>>()
        .join(",");
    let mut paths: Vec<_> = cols.iter().map(|_| Candidates::default()).collect();
    let mut size = 0;
    for (c, table) in endpoints {
        if paths.iter().all(|p| p.per_row) {
            break;
        }
        for row in c.query_iter(format!("SELECT {fields} FROM {}", ident(table)))? {
            let row = row?;
            for (i, set) in paths.iter_mut().enumerate() {
                let bytes = match row.as_ref(i) {
                    Some(mysql::Value::NULL) => continue,
                    Some(mysql::Value::Bytes(b)) => b,
                    _ => bail!("expected JSON text"),
                };
                set.observe(bytes, &mut size)?;
            }
        }
        ensure!(c.warnings() == 0, "warnings inspecting JSON in {table}");
    }
    Ok(cols
        .into_iter()
        .zip(paths)
        .map(|(c, p)| (c.name.clone(), p.finish()))
        .collect())
}

pub fn checksum(paths: &Paths) -> Result<Option<String>> {
    if paths.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        blake3::hash(&serde_json::to_vec(paths)?)
            .to_hex()
            .to_string(),
    ))
}

pub fn validate(t: &Table, mode: config::JsonMode) -> Result<()> {
    if mode == config::JsonMode::Text {
        ensure!(
            t.json_paths.is_empty() && t.json_checksum.is_none(),
            "unexpected typed JSON metadata in text dump: {}",
            t.name
        );
        return Ok(());
    }
    ensure!(
        t.json_checksum == checksum(&t.json_paths)?,
        "JSON path checksum mismatch: {}",
        t.name
    );
    let mut bytes = 0;
    let mut n = 0;
    for col in t.read_columns().filter(|c| c.json()) {
        n += 1;
        let paths = t
            .json_paths
            .get(&col.name)
            .context("missing JSON type paths; re-export from the original database")?;
        let Projection::Fixed(paths) = paths else {
            continue;
        };
        bytes += paths.iter().map(String::len).sum::<usize>();
        ensure!(
            bytes <= INLINE_BYTES
                && paths.len() <= INLINE_PATHS
                && paths.iter().all(|p| p.starts_with('$'))
                && paths.windows(2).all(|w| w[0] < w[1]),
            "invalid JSON paths for {}.{}",
            t.name,
            col.name
        );
    }
    ensure!(
        n == t.json_paths.len(),
        "unknown JSON columns for {}",
        t.name
    );
    Ok(())
}

pub fn projections(name: &str, plan: &Projection, fields: &mut Vec<String>) {
    let Projection::Fixed(paths) = plan else {
        fields.push(row_projection(name));
        return;
    };
    for group in paths.chunks(GROUP) {
        let types = group
            .iter()
            .map(|path| {
                if path == "$" {
                    format!("JSON_TYPE({})", ident(name))
                } else {
                    format!("JSON_TYPE(JSON_EXTRACT({},{}))", ident(name), lit(path))
                }
            })
            .collect::<Vec<_>>();
        fields.push(format!("JSON_ARRAY({})", types.join(",")));
    }
}

// Enumerate the children of this exact row. Keep the CTE path as JSON
// text, so its width is not inferred from the one-character root path.
// JSON_TABLE ordinality supplies the array index, never row identity.
fn row_projection(name: &str) -> String {
    format!(
        "(WITH RECURSIVE __wr_nodes AS (
      SELECT CAST(JSON_QUOTE('$') AS JSON) p, __wr_source.{} AS v
      UNION ALL
      SELECT CAST(JSON_QUOTE(CONCAT(JSON_UNQUOTE(n.p),
        IF(JSON_TYPE(n.v)='ARRAY',CONCAT('[',k.i-1,']'),
           CONCAT('.',JSON_QUOTE(JSON_UNQUOTE(k.node)))))) AS JSON),
        IF(JSON_TYPE(n.v)='ARRAY',k.node,
           JSON_EXTRACT(n.v,CONCAT('$.',JSON_QUOTE(JSON_UNQUOTE(k.node)))))
      FROM __wr_nodes n JOIN JSON_TABLE(
        IF(JSON_TYPE(n.v)='ARRAY',n.v,JSON_KEYS(n.v)),'$[*]'
        COLUMNS(i FOR ORDINALITY,node JSON PATH '$')) k
      WHERE JSON_TYPE(n.v) IN ('OBJECT','ARRAY'))
      SELECT JSON_ARRAYAGG(JSON_ARRAY(p,JSON_TYPE(v))) FROM __wr_nodes
      WHERE JSON_TYPE(v) NOT IN ('OBJECT','ARRAY','NULL','BOOLEAN'))",
        ident(name)
    )
}

fn code(ty: &str) -> Result<Option<&'static str>> {
    Ok(Some(match ty {
        "STRING" | "INTEGER" | "DOUBLE" => return Ok(None),
        "UNSIGNED INTEGER" => "u",
        "DECIMAL" => "d",
        "DATE" => "date",
        "TIME" => "time",
        "DATETIME" => "dt",
        "TIMESTAMP" => "ts",
        "BLOB" | "BIT" | "OPAQUE" => "bin",
        other => bail!("unsupported JSON scalar type {other}"),
    }))
}

pub fn encode<'a>(
    raw: Option<&[u8]>,
    plan: Option<&Projection>,
    live: bool,
    mut next: impl FnMut() -> Result<Option<&'a [u8]>>,
) -> Result<Option<Vec<u8>>> {
    let mut types = BTreeMap::new();
    let row = matches!(plan, Some(Projection::PerRow));
    match plan {
        Some(Projection::PerRow) => {
            if let Some(data) = next()? {
                for (path, ty) in serde_json::from_slice::<Vec<(String, String)>>(data)? {
                    ensure!(
                        types.insert(path, ty).is_none(),
                        "duplicate JSON scalar path"
                    );
                }
            }
        }
        Some(Projection::Fixed(paths)) => {
            for group in paths.chunks(GROUP) {
                let values: Vec<Option<String>> =
                    serde_json::from_slice(next()?.context("missing JSON type list")?)?;
                ensure!(values.len() == group.len(), "invalid JSON type count");
                for (path, ty) in group.iter().zip(values) {
                    if let Some(ty) = ty {
                        types.insert(path.clone(), ty);
                    }
                }
            }
        }
        None => (),
    }
    let Some(raw) = raw else {
        ensure!(
            !row || types.is_empty(),
            "unexpected JSON metadata for SQL NULL"
        );
        return Ok(None);
    };
    let mut tags = Vec::new();
    let text = canonical(raw, |path, _| {
        if !row && !types.contains_key(path) {
            ensure!(
                !live,
                "unplanned JSON scalar path during live comparison; stop writes and retry"
            );
            // An append may encounter destination-only keys. The static
            // projection only covers paths represented in the dump.
            if let Some(Projection::Fixed(paths)) = plan {
                ensure!(
                    paths.binary_search_by(|v| v.as_str().cmp(path)).is_err(),
                    "missing JSON scalar type"
                );
            }
            return Ok(());
        }
        let ty = types.remove(path).context("missing JSON scalar type")?;
        if let Some(kind) = code(&ty)? {
            tags.push((path.to_owned(), kind));
        }
        Ok(())
    })?;
    if row {
        ensure!(
            types.values().all(|ty| ty == "STRING"),
            "unexpected JSON type path"
        );
    }
    tags.sort_unstable();
    if tags.is_empty() {
        return Ok(Some(text.into_bytes()));
    }
    // '!' cannot begin a JSON document. The tag line is confined to the
    // encoded cell and is also included in its readback digest.
    let mut result = vec![b'!'];
    serde_json::to_writer(&mut result, &tags)?;
    result.push(b'\n');
    result.extend_from_slice(text.as_bytes());
    Ok(Some(result))
}

pub struct Helper {
    name: String,
    // Each field stores one SQL domain. For wide documents pack values
    // vertically and address them by (ordinal, column), never fetch order.
    columns: Vec<(String, Vec<String>)>,
    packed: bool,
}

impl Helper {
    fn field(&mut self, ty: &str, value: String) -> String {
        let index = if self.packed {
            self.columns.iter().position(|(kind, _)| kind == ty)
        } else {
            None
        }
        .unwrap_or_else(|| {
            self.columns.push((ty.to_owned(), Vec::new()));
            self.columns.len() - 1
        });
        let values = &mut self.columns[index].1;
        let row = values.len();
        values.push(value);
        if self.packed {
            format!("JSON_EXTRACT(__wr_cells,'$.\"{row}\"[{index}]')")
        } else {
            format!("j{index}")
        }
    }

    fn source(&self) -> String {
        let table = ident(&self.name);
        if !self.packed {
            return table;
        }
        let fields = (1..=self.columns.len())
            .map(|i| format!("j{i}"))
            .collect::<Vec<_>>()
            .join(",");
        format!("(SELECT JSON_OBJECTAGG(CAST(j0 AS CHAR),JSON_ARRAY({fields})) AS __wr_cells FROM {table}) AS __wr_typed")
    }

    pub fn setup(&self, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<()> {
        let mut fields = Vec::new();
        if self.packed {
            fields.push("j0 BIGINT NOT NULL".to_owned());
        }
        let mut count = 0;
        for (ty, values) in &self.columns {
            fields.push(format!("j{} {ty} NULL", fields.len()));
            count = count.max(values.len());
        }
        emit(&format!(
            "CREATE TEMPORARY TABLE {} ({})",
            ident(&self.name),
            fields.join(",")
        ))?;
        let mut sql = format!("INSERT INTO {} VALUES ", ident(&self.name));
        for row in 0..count {
            if row != 0 {
                sql.push(',');
            }
            sql.push('(');
            if self.packed {
                sql.push_str(&row.to_string());
            }
            for (i, (_, values)) in self.columns.iter().enumerate() {
                if self.packed || i != 0 {
                    sql.push(',');
                }
                sql.push_str(values.get(row).map_or("NULL", String::as_str));
            }
            sql.push(')');
        }
        emit(&sql)
    }

    pub fn drop_sql(&self) -> String {
        format!("DROP TEMPORARY TABLE {}", ident(&self.name))
    }
}

fn binary(raw: &str, helper: &mut Helper) -> Result<String> {
    let text: String = serde_json::from_str(raw)?;
    let (kind, body) = text
        .strip_prefix("base64:type")
        .and_then(|s| s.split_once(':'))
        .context("invalid opaque JSON encoding")?;
    let bytes = STANDARD.decode(
        body.bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .collect::<Vec<_>>(),
    )?;
    let hex = format!("UNHEX('{}')", hex::encode(&bytes));
    let ty = match kind {
        "15" => return Ok(hex),
        "16" => {
            ensure!((1..=8).contains(&bytes.len()), "invalid JSON BIT width");
            let num = bytes.iter().fold(0u64, |n, &b| (n << 8) | u64::from(b));
            return Ok(helper.field(&format!("BIT({})", 8 * bytes.len()), num.to_string()));
        }
        "254" if bytes.len() <= 255 => {
            return Ok(helper.field(&format!("BINARY({})", bytes.len()), hex))
        }
        "249" => "TINYBLOB",
        "250" => "MEDIUMBLOB",
        "251" => "LONGBLOB",
        "252" => "BLOB",
        _ => bail!("unsupported opaque JSON type {kind}"),
    };
    Ok(helper.field(ty, hex))
}

pub fn expression(
    raw: &[u8],
    column: usize,
    t: &Table,
    helpers: &mut Vec<Helper>,
) -> Result<String> {
    let (tags, body) =
        raw[1..].split_at(memchr::memchr(b'\n', &raw[1..]).context("invalid typed JSON header")?);
    let tags: Vec<(String, String)> = serde_json::from_slice(tags)?;
    ensure!(!tags.is_empty(), "missing typed JSON tags");
    let mut leaves = BTreeMap::new();
    for (path, _) in &tags {
        ensure!(
            leaves.insert(path.as_str(), None).is_none(),
            "duplicate typed JSON path"
        );
    }
    let json = canonical(&body[1..], |path, raw| {
        if let Some(v) = leaves.get_mut(path) {
            *v = Some(raw);
        }
        Ok(())
    })?;
    let mut name = format!("__wr_json_{column}");
    if name.eq_ignore_ascii_case(&t.name) {
        name.push('_');
    }
    let mut helper = Helper {
        name,
        columns: vec![],
        packed: tags.len() > GROUP,
    };
    // A single variadic operation avoids nesting a call for each chunk,
    // and avoids copying the growing SQL prefix on each iteration.
    let mut sql = String::from("JSON_REPLACE(");
    sql.push_str(&mysql::Value::Bytes(json.into_bytes()).as_sql(false));
    for (path, kind) in &tags {
        let raw = leaves[path.as_str()].context("JSON tag does not identify a scalar")?;
        let expr = match kind.as_str() {
            "u" => format!("CAST({} AS UNSIGNED)", raw.parse::<u64>()?),
            "d" => {
                let value = raw.strip_prefix('-').unwrap_or(raw);
                let (int, frac) = value.split_once('.').unwrap_or((value, ""));
                ensure!(
                    !int.is_empty()
                        && int.bytes().chain(frac.bytes()).all(|v| v.is_ascii_digit())
                        && frac.len() <= 30
                        && int.len() + frac.len() <= 65,
                    "unsupported JSON decimal"
                );
                format!("CAST({} AS DECIMAL(65,{}))", lit(raw), frac.len())
            }
            "date" | "time" | "dt" | "ts" => {
                let text: String = serde_json::from_str(raw)?;
                let ty = match kind.as_str() {
                    "date" => "DATE",
                    "time" => "TIME(6)",
                    "dt" => "DATETIME(6)",
                    _ => "TIMESTAMP(6)",
                };
                if kind == "ts" {
                    helper.field(ty, lit(&text))
                } else {
                    format!("CAST({} AS {ty})", lit(&text))
                }
            }
            "bin" => binary(raw, &mut helper)?,
            _ => bail!("unknown JSON type tag"),
        };
        sql.push(',');
        sql.push_str(&lit(path));
        sql.push(',');
        sql.push_str(&expr);
    }
    sql.push(')');
    if !helper.columns.is_empty() {
        sql = format!("(SELECT {sql} FROM {})", helper.source());
        helpers.push(helper);
    }
    Ok(sql)
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Create,
    Insert,
    Drop,
}

pub fn helper_sql(sql: &str) -> Option<(&str, Action)> {
    for (prefix, action) in [
        ("CREATE TEMPORARY TABLE ", Action::Create),
        ("INSERT INTO ", Action::Insert),
        ("DROP TEMPORARY TABLE ", Action::Drop),
    ] {
        let Some(rest) = sql
            .strip_prefix(prefix)
            .and_then(|s| s.strip_prefix("\x60__wr_json_"))
        else {
            continue;
        };
        let (id, tail) = rest.split_once('\x60')?;
        id.strip_suffix('_').unwrap_or(id).parse::<usize>().ok()?;
        let valid = match action {
            Action::Create => tail.starts_with(" (j0 ") && tail.ends_with(')'),
            Action::Insert => tail.starts_with(" VALUES (") && tail.ends_with(')'),
            Action::Drop => tail.is_empty(),
        };
        if valid {
            return Some((id, action));
        }
    }
    None
}

// An auxiliary INSERT must only ever address a temporary table created
// earlier in this file. Never count these rows as destination rows.
#[derive(Default)]
pub struct Helpers(BTreeMap<String, bool>);

impl Helpers {
    pub fn step(&mut self, id: &str, action: Action) -> Result<()> {
        let valid = match action {
            Action::Create => self.0.insert(id.to_owned(), false).is_none(),
            Action::Insert => self
                .0
                .get_mut(id)
                .is_some_and(|filled| !std::mem::replace(filled, true)),
            Action::Drop => self.0.remove(id) == Some(true),
        };
        ensure!(valid, "out of order JSON temporary table statement");
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        ensure!(
            self.0.is_empty(),
            "incomplete JSON temporary table statements"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_json_values_have_unambiguous_paths_and_exact_numbers() -> Result<()> {
        let raw=br#"{ "a.b": [1, {"say\"hi": 12345678901234567890.012300}], "$serde_json::private::Number":"abc", "day":"2024-03-15" }"#;
        let mut leaves = BTreeMap::new();
        let text = canonical(raw, |path, value| {
            leaves.insert(path.to_owned(), value);
            Ok(())
        })?;
        assert!(text.contains("12345678901234567890.012300"));
        assert_eq!(
            leaves[r#"$."a.b"[1]."say\"hi""#],
            "12345678901234567890.012300"
        );
        assert_eq!(leaves[r#"$."day""#], r#""2024-03-15""#);
        assert_eq!(leaves.len(), 3);
        assert_eq!(canonical(text.as_bytes(), |_, _| Ok(()))?, text);
        Ok(())
    }

    #[test]
    fn metadata_distinguishes_temporals_unsigned_and_missing_paths() -> Result<()> {
        let paths = Some(&Projection::Fixed(vec!["$".to_owned(), "$[0]".to_owned()]));
        let typed = encode(Some(b"7"), paths, false, || {
            Ok(Some(br#"["UNSIGNED INTEGER","UNSIGNED INTEGER"]"#))
        })?
        .unwrap();
        assert_eq!(typed, b"![[\"$\",\"u\"]]\n7");
        let regular = encode(Some(b"7"), paths, false, || {
            Ok(Some(br#"["INTEGER","INTEGER"]"#))
        })?
        .unwrap();
        assert_eq!(regular, b"7");
        assert_eq!(
            encode(None, paths, false, || Ok(Some(b"[null,null]")))?,
            None
        );
        assert_eq!(
            encode(Some(b"null"), paths, false, || Ok(Some(b"[\"NULL\",null]")))?.unwrap(),
            b"null"
        );
        let text = br#""2004-01-01""#;
        for ty in ["DATE", "STRING"] {
            let tags = format!("[\"{ty}\",null]");
            let encoded = encode(Some(text), paths, false, || Ok(Some(tags.as_bytes())))?.unwrap();
            assert_eq!(encoded == text, ty == "STRING");
        }
        assert!(encode(Some(b"7"), paths, false, || Ok(Some(b"[]"))).is_err());
        assert!(encode(Some(b"7"), paths, false, || Ok(Some(b"[null,null]"))).is_err());
        Ok(())
    }

    #[test]
    fn unexpected_live_paths_fail_without_breaking_file_append() -> Result<()> {
        let paths = Projection::Fixed(vec![]);
        let raw = br#"{"only_on_target":"2021-09-15"}"#;
        assert!(encode(Some(raw), Some(&paths), true, || unreachable!()).is_err());
        assert_eq!(
            encode(Some(raw), Some(&paths), false, || unreachable!())?.unwrap(),
            raw
        );
        Ok(())
    }

    #[test]
    fn discovery_changes_plan_without_discarding_other_columns() -> Result<()> {
        let mut bytes = 0;
        let mut small = Candidates::default();
        let mut large = Candidates::default();
        small.observe(br#"{"x":1}"#, &mut bytes)?;
        let small_size = bytes;
        for i in 0..=INLINE_PATHS {
            large.observe(format!(r#"{{"item{i}":{i}}}"#).as_bytes(), &mut bytes)?;
        }
        assert!(matches!(large.finish(), Projection::PerRow));
        assert_eq!(bytes, small_size);
        assert!(matches!(small.finish(),Projection::Fixed(v) if v==[r#"$."x""#]));
        let mut long = Candidates::default();
        long.observe(
            format!(r#"{{"{}":123}}"#, "m".repeat(INLINE_BYTES)).as_bytes(),
            &mut bytes,
        )?;
        assert!(matches!(long.finish(), Projection::PerRow));
        assert_eq!(bytes, small_size);
        Ok(())
    }

    #[test]
    fn per_row_types_are_order_independent_and_complete() -> Result<()> {
        let raw = br#"[7,2.00,"2002-03-04","ordinary",4]"#;
        let row = Some(&Projection::PerRow);
        let fixed = Projection::Fixed(vec![
            "$[0]".into(),
            "$[1]".into(),
            "$[2]".into(),
            "$[4]".into(),
        ]);
        let value = encode(Some(raw), row, true, || {
            Ok(Some(br#"[["$[2]","DATE"],["$[4]","INTEGER"],["$[3]","STRING"],["$[0]","UNSIGNED INTEGER"],["$[1]","DECIMAL"]]"#))
        })?;
        assert_eq!(
            value,
            encode(Some(raw), Some(&fixed), true, || Ok(Some(
                br#"["UNSIGNED INTEGER","DECIMAL","DATE","INTEGER"]"#
            )))?
        );
        for bad in [
            r#"[]"#,
            r#"[["$","INTEGER"],["$","INTEGER"]]"#,
            r#"[["$","DECIMAL"],["$.x","INTEGER"]]"#,
        ] {
            assert!(encode(Some(b"7"), row, true, || Ok(Some(bad.as_bytes()))).is_err());
        }
        assert!(encode(Some(b"7"), row, true, || Ok(None)).is_err());
        assert_eq!(encode(None, row, true, || Ok(None))?, None);
        assert_eq!(
            encode(Some(b"null"), row, true, || Ok(None))?.unwrap(),
            b"null"
        );
        Ok(())
    }

    #[test]
    fn packed_helpers_group_by_sql_domain() -> Result<()> {
        let mut helper = Helper {
            name: "__wr_json_0".into(),
            packed: true,
            columns: vec![],
        };
        for i in 0..4100 {
            helper.field("BIT(16)", i.to_string());
        }
        helper.field("TIMESTAMP(6)", "'2024-01-01 00:00:00.000000'".into());
        assert_eq!(helper.columns.len(), 2);
        let mut commands = vec![];
        helper.setup(&mut |s| {
            commands.push(s.to_owned());
            Ok(())
        })?;
        assert_eq!(commands.len(), 2);
        assert!(commands[1].ends_with("(4099,4099,NULL)"));
        assert!(commands.iter().all(|s| helper_sql(s).is_some()));
        Ok(())
    }

    #[test]
    fn helper_lifecycle_is_local_to_one_file() -> Result<()> {
        let mut helpers = Helpers::default();
        assert!(helpers.step("1", Action::Insert).is_err());
        helpers.step("1", Action::Create)?;
        helpers.step("1", Action::Insert)?;
        assert!(helpers.step("1", Action::Insert).is_err());
        helpers.step("1", Action::Drop)?;
        assert!(helpers.step("1", Action::Insert).is_err());
        helpers.finish()?;
        assert!(helper_sql("INSERT INTO \x60__wr_json_1\x60 (\x60id\x60) VALUES (1)").is_none());
        assert!(helper_sql("INSERT INTO \x60__wr_json_12\x60 VALUES (1)").is_some());
        Ok(())
    }
}
