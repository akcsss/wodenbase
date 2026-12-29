use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use storage::Artifact;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub sql_type: String,
    pub binary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
}
impl Column {
    pub(crate) fn base_type(&self) -> &str {
        self.sql_type.split(['(', ' ']).next().unwrap_or("")
    }
    fn text(&self) -> bool {
        matches!(
            self.base_type().to_ascii_lowercase().as_str(),
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext"
        )
    }

    pub fn encoded_text(&self) -> bool {
        self.charset
            .as_deref()
            .is_some_and(|v| !matches!(v, "utf8mb3" | "utf8mb4" | "utf8"))
    }

    pub fn hex_input(&self) -> bool {
        self.binary || self.encoded_text()
    }

    pub fn json(&self) -> bool {
        self.sql_type.eq_ignore_ascii_case("json")
    }
    pub fn spatial(&self) -> bool {
        matches!(
            self.base_type().to_ascii_lowercase().as_str(),
            "geometry"
                | "point"
                | "polygon"
                | "linestring"
                | "multipoint"
                | "multilinestring"
                | "multipolygon"
                | "geometrycollection"
                | "geomcollection"
        )
    }
    pub fn vector(&self) -> bool {
        self.base_type().eq_ignore_ascii_case("vector")
    }
    pub fn float(&self) -> bool {
        self.base_type().eq_ignore_ascii_case("float")
    }
    pub(crate) fn projection(&self) -> String {
        let name = ident(&self.name);
        if domain::numeric(self) {
            format!("CAST({name} AS UNSIGNED)")
        } else if self.float() {
            // Direct FLOAT text is rounded for display, even for large
            // integers. Widen binary32 exactly before server formatting,
            // both during export and when reading the target for validation.
            format!("CAST({name} AS DOUBLE)")
        } else if self.spatial() {
            // Internal geometry bytes can use a different axis order than
            // standard WKB. Pair the server's constructor and serializer.
            format!("CONCAT(ST_SRID({name}),':',HEX(ST_AsWKB({name})))")
        } else if self.vector() {
            format!("HEX(VECTOR_TO_BINARY({name}))")
        } else if self.hex_input() {
            format!("HEX({name})")
        } else {
            name
        }
    }
}

// Index name, key position, column (None for expressions), non-unique flag.
pub(crate) type KeyPart = (String, u64, Option<String>, u8);
pub fn indexes(c: &mut Conn, db: &str) -> Result<BTreeMap<String, Vec<KeyPart>>> {
    let mut by_table = BTreeMap::<String, Vec<KeyPart>>::new();
    let sql = format!(
        "SELECT TABLE_NAME,INDEX_NAME,SEQ_IN_INDEX,COLUMN_NAME,NON_UNIQUE
        FROM information_schema.statistics WHERE TABLE_SCHEMA={}",
        lit(db)
    );
    for row in c.query_iter(sql)? {
        let (t, name, pos, col, non_unique) = mysql::from_row_opt(row?)?;
        by_table
            .entry(t)
            .or_default()
            .push((name, pos, col, non_unique));
    }
    for keys in by_table.values_mut() {
        keys.sort()
    }
    Ok(by_table)
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Generated {
    pub ordinal: usize,
    #[serde(flatten)]
    pub column: Column,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Table {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub json_paths: json::Paths,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_checksum: Option<String>,
    #[serde(skip)]
    pub source_name: Option<String>,
    pub name: String,
    pub ddl: Artifact,
    pub columns: Vec<Column>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated: Vec<Generated>,
    pub split_key: Option<String>,
    pub parents: Vec<String>,
    pub rows: u64,
    pub indexes: Vec<KeyPart>,
}
#[derive(Serialize, Deserialize)]
pub struct Object {
    pub kind: String,
    pub name: String,
    pub ddl: Artifact,
    pub definer: String,
    pub sql_mode: Option<String>,
    pub time_zone: Option<String>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation: Option<creation::Creation>,
}
impl Table {
    // Empty paths mean plain wire text. A typed plan has an entry for
    // every JSON column, even when no candidate paths were found.
    pub fn plan_json(&mut self, c: &mut Conn, mode: config::JsonMode) -> Result<()> {
        if mode == config::JsonMode::Typed {
            self.json_paths = json::discover(c, self)?;
            self.json_checksum = json::checksum(&self.json_paths)?;
        }
        Ok(())
    }

    pub fn file_name(&self) -> &str {
        self.source_name.as_deref().unwrap_or(&self.name)
    }
    // File positions always follow the writable columns. The trailing
    // projections participate only in the digest and never enter the files.
    pub fn read_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns
            .iter()
            .chain(self.generated.iter().map(|g| &g.column))
    }
    pub fn check_layout(&self, ddl: &str) -> Result<()> {
        if self.generated.is_empty() && !ddl.contains("GENERATED ALWAYS") {
            return Ok(());
        }
        let words = definition::tokens(ddl, true)?;
        let mut writable = self.columns.iter();
        let mut generated = self.generated.iter();
        let mut ordinal = 0;
        for clause in definition::clauses(&words)? {
            let Some(token) = clause
                .first()
                .filter(|name| name.starts_with(char::from(96)))
            else {
                continue;
            };
            ordinal += 1;
            let name = definition::identifier(token)?;
            let expected = if clause
                .windows(3)
                .any(|w| w == ["GENERATED", "ALWAYS", "AS"])
            {
                let entry = generated.next().context(
                    "missing generated column metadata, re-export the original database",
                )?;
                ensure!(
                    entry.ordinal == ordinal,
                    "generated column position mismatch: {}.{name}",
                    self.name
                );
                &entry.column
            } else {
                writable
                    .next()
                    .context("missing writable column metadata")?
            };
            ensure!(
                expected.name == name,
                "column order mismatch: {}.{name}",
                self.name
            );
        }
        ensure!(
            writable.next().is_none() && generated.next().is_none(),
            "extra column metadata in {}",
            self.name
        );
        Ok(())
    }
    pub fn has_calendar(&self) -> bool {
        self.read_columns().any(|c| {
            let ty = c.base_type();
            ty.eq_ignore_ascii_case("date") || ty.eq_ignore_ascii_case("datetime")
        })
    }

    pub fn has_timestamp(&self) -> bool {
        self.read_columns()
            .any(|c| c.base_type().eq_ignore_ascii_case("timestamp"))
    }

    pub fn has_encoded_text(&self) -> bool {
        self.read_columns().any(Column::encoded_text)
    }

    pub fn has_domains(&self) -> bool {
        self.columns.iter().any(domain::numeric)
    }
    pub fn names(&self) -> String {
        self.columns
            .iter()
            .map(|c| ident(&c.name))
            .collect::<Vec<_>>()
            .join(",")
    }
    // V1 hashes native text rows in catalog order. Fall back whenever
    // our SELECT adds expressions, extra fields, or a different order.
    pub fn native_digest(&self) -> bool {
        self.generated.is_empty()
            && self
                .columns
                .iter()
                .all(|c| !c.json() && c.projection() == ident(&c.name))
    }

    pub fn select(&self, db: &str) -> String {
        self.select_named(db, &self.name)
    }
    pub fn select_named(&self, db: &str, name: &str) -> String {
        let mut fields = vec![];
        for col in self.read_columns() {
            fields.push(col.projection());
            // Hash both the source octets and their Unicode interpretation.
            // Different byte sequences can render as the same text, and
            // mappings of the same code can differ between servers.
            if col.encoded_text() {
                fields.push(ident(&col.name));
            }
            if let Some(paths) = self.json_paths.get(&col.name) {
                json::projections(&col.name, paths, &mut fields);
            }
        }
        let fields = fields.join(",");
        let alias = if self
            .json_paths
            .values()
            .any(|p| matches!(p, json::Projection::PerRow))
        {
            " AS __wr_source"
        } else {
            ""
        };
        format!("SELECT {fields} FROM {}.{}{alias}", ident(db), ident(name))
    }
}

pub fn text_checksum(tables: &[Table], parts: &[storage::Part]) -> Result<Option<String>> {
    let mut layout = vec![];
    for t in tables {
        for col in t.read_columns() {
            ensure!(
                col.text() == col.charset.is_some() && !(col.binary && col.charset.is_some()),
                "missing or inconsistent text encoding for {}.{}; re-export from the original database",
                t.name, col.name
            );
            if let Some(cs) = &col.charset {
                layout.push((&t.name, &col.name, cs));
            }
        }
    }
    let mut aliases = vec![];
    for p in parts.iter().filter(|p| p.text_aliases) {
        ensure!(
            tables.get(p.table).is_some_and(Table::has_encoded_text),
            "unexpected text alias flag"
        );
        aliases.push((p.table, &p.file.path));
    }
    if layout.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        blake3::hash(&serde_json::to_vec(&(layout, aliases))?)
            .to_hex()
            .to_string(),
    ))
}

type ColumnInfo = (String, String, String, String, Option<String>);
pub struct Columns {
    pub writable: Vec<Column>,
    pub generated: Vec<Generated>,
}
pub fn columns(c: &mut Conn, db: &str, table: &str) -> Result<Columns> {
    let rows = c.query(format!(
        "SELECT COLUMN_NAME,DATA_TYPE,COLUMN_TYPE,EXTRA,CHARACTER_SET_NAME FROM information_schema.columns
         WHERE TABLE_SCHEMA={} AND TABLE_NAME={} ORDER BY ORDINAL_POSITION",
        lit(db),
        lit(table)
    ))?;
    parse_columns(table, rows)
}

pub fn schema_columns(c: &mut Conn, db: &str) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
    let mut columns = BTreeMap::<String, Vec<ColumnInfo>>::new();
    let sql=format!(
        "SELECT TABLE_NAME,COLUMN_NAME,DATA_TYPE,COLUMN_TYPE,EXTRA,CHARACTER_SET_NAME
         FROM information_schema.columns WHERE TABLE_SCHEMA={} ORDER BY TABLE_NAME,ORDINAL_POSITION",lit(db));
    for row in c.query_iter(sql)? {
        let (table, name, ty, sql_type, extra, charset) = mysql::from_row_opt(row?)?;
        columns
            .entry(table)
            .or_default()
            .push((name, ty, sql_type, extra, charset));
    }
    Ok(columns)
}
pub fn parse_columns(table: &str, rows: Vec<ColumnInfo>) -> Result<Columns> {
    let mut writable = vec![];
    let mut generated = vec![];
    for (offset, (name, ty, sql_type, extra, charset)) in rows.into_iter().enumerate() {
        let ty = ty.to_lowercase();
        let extra = extra.to_uppercase();
        let binary = matches!(
            ty.as_str(),
            "binary"
                | "varbinary"
                | "blob"
                | "tinyblob"
                | "mediumblob"
                | "longblob"
                | "bit"
                | "vector"
        );
        let mut column = Column {
            name,
            sql_type: if sql_type.eq_ignore_ascii_case("geomcollection") {
                "geometrycollection".into()
            } else {
                sql_type
            },
            binary,
            charset: None,
        };
        if column.text() {
            let cs = charset
                .with_context(|| format!("missing character set for {table}.{}", column.name))?;
            ensure!(
                !cs.is_empty(),
                "empty character set for {table}.{}",
                column.name
            );
            column.charset = Some(cs.to_ascii_lowercase());
        }
        if extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED") {
            generated.push(Generated {
                ordinal: offset + 1,
                column,
            });
        } else {
            writable.push(column);
        }
    }
    ensure!(
        !writable.is_empty() || !generated.is_empty(),
        "no columns for {table}"
    );
    Ok(Columns {
        writable,
        generated,
    })
}

// Use the index order, not column ordinal order. Equal leading values stay
// together, even when the remaining primary key components are strings.
fn integer_prefix(columns: &[Column], indexes: &[KeyPart]) -> Option<String> {
    let name = indexes
        .iter()
        .find(|(idx, seq, _, _)| idx == "PRIMARY" && *seq == 1)?
        .2
        .as_ref()?;
    let col = columns.iter().find(|c| &c.name == name)?;
    let ty = col.sql_type.split(['(', ' ']).next()?.to_ascii_lowercase();
    matches!(
        ty.as_str(),
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint"
    )
    .then(|| name.clone())
}

#[test]
fn index_order_determines_prefix() {
    let cols = vec![
        Column {
            name: "suffix".into(),
            sql_type: "varchar(30)".into(),
            binary: false,
            charset: None,
        },
        Column {
            name: "bucket".into(),
            sql_type: "bigint(20) unsigned".into(),
            binary: false,
            charset: None,
        },
    ];
    let mut keys = vec![
        ("PRIMARY".into(), 2, Some("suffix".into()), 0),
        ("PRIMARY".into(), 1, Some("bucket".into()), 0),
    ];
    assert_eq!(integer_prefix(&cols, &keys).as_deref(), Some("bucket"));
    keys[0].1 = 1;
    keys[1].1 = 2;
    assert!(integer_prefix(&cols, &keys).is_none());
}

pub fn show(c: &mut Conn, kind: &str, name: &str) -> Result<mysql::Row> {
    c.query_first(format!("SHOW CREATE {kind} {}", ident(name)))?
        .with_context(|| format!("missing {kind} {name}"))
}

pub fn table_names(c: &mut Conn, db: &str) -> Result<Vec<String>> {
    Ok(c.query(format!(
        "SELECT TABLE_NAME FROM information_schema.tables
         WHERE TABLE_SCHEMA={} AND TABLE_TYPE='BASE TABLE' ORDER BY TABLE_NAME",
        lit(db)
    ))?)
}

pub fn tables(c: &mut Conn, cfg: &Config) -> Result<Vec<Table>> {
    let db = &cfg.database;
    let names = table_names(c, db)?;
    let mut references = foreign::inventory(c, db)?;
    let mut indexes = indexes(c, db)?;
    let mut all_columns = schema_columns(c, db)?;
    let mut tables = vec![];
    for name in names {
        let definition: String = show(c, "TABLE", &name)?
            .get(1)
            .context("missing table definition")?;
        let keys = references.remove(&name).unwrap_or_default();
        ensure!(
            keys == foreign::parse(db, &definition)?,
            "foreign key definition not represented in SHOW CREATE for {name}"
        );
        let parents = foreign::internal(&keys, db);
        for key in keys.values().filter(|k| k.database != *db) {
            eprintln!(
                "{name} requires external parent {}.{} on the target",
                key.database, key.parent
            );
        }
        let ddl = Artifact::sql(
            cfg,
            format!("schema/tables/{:06}.sql", tables.len()),
            &definition,
        )?;
        let Columns {
            writable: columns,
            generated,
        } = parse_columns(&name, all_columns.remove(&name).unwrap_or_default())?;
        let keys = indexes.remove(&name).unwrap_or_default();
        let split_key = integer_prefix(&columns, &keys);
        let mut table = Table {
            json_paths: Default::default(),
            json_checksum: None,
            source_name: None,
            indexes: keys,
            name,
            ddl,
            columns,
            generated,
            split_key,
            parents,
            rows: 0,
        };
        table.check_layout(&definition)?;
        table.plan_json(c, cfg.json_mode.unwrap_or_default())?;
        tables.push(table);
    }
    Ok(tables)
}

pub const KINDS: [&str; 5] = ["FUNCTION", "PROCEDURE", "VIEW", "TRIGGER", "EVENT"];

pub fn inventory(
    c: &mut Conn,
    db: &str,
    target: names::Target,
) -> Result<Vec<(String, String, String)>> {
    let mut all = Vec::new();
    for kind in KINDS {
        let (field, source, condition) = match kind {
            "VIEW" => ("TABLE_NAME", "views", "TABLE_SCHEMA"),
            "EVENT" => ("EVENT_NAME", "events", "EVENT_SCHEMA"),
            "TRIGGER" => ("TRIGGER_NAME", "triggers", "TRIGGER_SCHEMA"),
            _ => ("ROUTINE_NAME", "routines", "ROUTINE_SCHEMA"),
        };
        let extra = match kind {
            "FUNCTION" | "PROCEDURE" => format!(" AND ROUTINE_TYPE={}", lit(kind)),
            "TRIGGER" => {
                " ORDER BY EVENT_OBJECT_TABLE,ACTION_TIMING,EVENT_MANIPULATION,ACTION_ORDER".into()
            }
            _ => String::new(),
        };
        let rows: Vec<(String, String)> = c.query(format!(
            "SELECT {field},DEFINER FROM information_schema.{source} WHERE {condition}={}{extra}",
            lit(db)
        ))?;
        // Wodenbase preserves routine and event spelling in INFORMATION_SCHEMA.
        // Compare using the same identity as the bound manifest, keeping definers exact.
        all.extend(rows.into_iter().map(|(mut name, definer)| {
            target.object(kind, &mut name);
            (kind.to_string(), name, definer)
        }));
    }
    all.extend(
        sequence::names(c, db)?
            .into_iter()
            .map(|name| (sequence::KIND.into(), name, String::new())),
    );
    Ok(all)
}

pub fn objects(c: &mut Conn, cfg: &Config) -> Result<Vec<Object>> {
    let mut out = vec![];
    // Export the original catalog spelling even when the source folds lookups.
    for (kind, name, definer) in inventory(c, &cfg.database, names::Target::Exact)? {
        if kind == sequence::KIND {
            out.push(sequence::export(c, cfg, name, out.len())?);
            continue;
        }
        let row = show(c, &kind, &name)?;
        let pos = match kind.as_str() {
            "VIEW" => 1,
            "EVENT" => 3,
            _ => 2,
        };
        let ddl = row
            .get::<Option<String>, _>(pos)
            .flatten()
            .with_context(|| format!("definition hidden for {kind} {name}"))?;
        let sql_mode = if kind == "VIEW" { None } else { row.get(1) };
        let time_zone = if kind == "EVENT" { row.get(2) } else { None };
        let creation = creation::Creation::read(&row, &kind)
            .with_context(|| format!("reading creation environment for {kind} {name}"))?;
        creation
            .encode(&ddl)
            .with_context(|| format!("encoding {kind} {name}"))?;
        let enabled = kind == "EVENT" && event_status(&ddl)?.1;
        let ddl = Artifact::sql(cfg, format!("schema/{kind}/{:06}.sql", out.len()), &ddl)?;
        out.push(Object {
            kind,
            name,
            ddl,
            definer,
            sql_mode,
            time_zone,
            enabled,
            creation: Some(creation),
        });
    }
    Ok(out)
}

// Locate the status in SHOW CREATE EVENT without touching literals, comments
// or the event body. An ambiguous definition must never be enabled on load.
pub fn event_status(sql: &str) -> Result<(String, bool)> {
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < b.len() {
                    let ch = b[i];
                    i += 1;
                    if ch == q {
                        break;
                    }
                    if ch == b'\\' && q != b'`' {
                        i += 1
                    }
                }
            }
            c if c.is_ascii_alphabetic() => {
                let start = i;
                while i < b.len() && b[i].is_ascii_alphanumeric() {
                    i += 1
                }
                match sql[start..i].to_ascii_uppercase().as_str() {
                    "ENABLE" => {
                        return Ok((format!("{}DISABLE{}", &sql[..start], &sql[i..]), true))
                    }
                    "DISABLE" => return Ok((sql.into(), false)),
                    "DO" => break,
                    _ => (),
                }
            }
            _ => i += 1,
        }
    }
    bail!("event has no explicit status")
}

// A level is ready only when every referenced table has been loaded.
pub fn levels(
    tables: &[Table],
    skip: &std::collections::HashSet<usize>,
    deferred: &std::collections::HashSet<usize>,
) -> Result<Vec<Vec<usize>>> {
    let mut done: BTreeSet<_> = skip.iter().map(|&i| tables[i].name.clone()).collect();
    let mut groups = vec![];
    while done.len() < tables.len() {
        let group: Vec<_> = tables
            .iter()
            .enumerate()
            .filter(|(id, t)| {
                !done.contains(&t.name)
                    && (deferred.contains(id) || t.parents.iter().all(|p| done.contains(p)))
            })
            .map(|(id, _)| id)
            .collect();
        ensure!(
            !group.is_empty(),
            "cyclic, self-referencing or missing FK dependency: {:?}",
            tables
                .iter()
                .filter(|t| !done.contains(&t.name))
                .map(|t| &t.name)
                .collect::<Vec<_>>()
        );
        done.extend(group.iter().map(|&i| tables[i].name.clone()));
        groups.push(group);
    }
    Ok(groups)
}

#[test]
fn event_keeps_body() {
    let (sql, on) =
        event_status("CREATE EVENT `enable` ON SCHEDULE EVERY 1 DAY ENABLE DO SELECT 'ENABLE'")
            .unwrap();
    assert!(on && sql.ends_with(" DISABLE DO SELECT 'ENABLE'"));
}

// Only split the ordinary secondary keys in canonical, line-oriented SHOW
// CREATE output. Never move unique keys, keys needed by FKs or AUTO_INCREMENT,
// or text that might be inside quoted multiline comments or expressions.
pub fn defer_indexes(name: &str, ddl: &str) -> Option<(String, String)> {
    let upper = ddl.to_ascii_uppercase();
    if upper.contains("FOREIGN KEY")
        || upper.contains("AUTO_INCREMENT")
        || upper.contains("PARTITION BY")
        || !upper.contains("PRIMARY KEY")
        || ddl.contains(['\'', '"', '\\'])
        || ddl.lines().any(|s| s.matches('`').count() % 2 != 0)
    {
        return None;
    }
    let (body, tail) = ddl.split_once("\n)")?;
    let mut keep = vec![];
    let mut keys = vec![];
    for line in body.lines() {
        if let Some(key) = line.strip_prefix("  KEY ") {
            if !key.ends_with([')', ',']) {
                return None;
            }
            keys.push(format!("ADD KEY {}", key.trim_end_matches(',')));
        } else {
            keep.push(line)
        }
    }
    if keys.is_empty() {
        return None;
    }
    let create = format!("{}\n){tail}", keep.join("\n").trim_end_matches(','));
    let alter = format!("ALTER TABLE {} {}", ident(name), keys.join(", "));
    Some((create, alter))
}

#[test]
fn secondary_keys_only() {
    let ddl="CREATE TABLE t (\n  i int,\n  PRIMARY KEY (i),\n  UNIQUE KEY u (i),\n  KEY k (i)\n) ENGINE=InnoDB";
    let (create, alter) = defer_indexes("t", ddl).unwrap();
    assert!(create.contains("UNIQUE KEY u (i)\n)"));
    assert!(alter.ends_with("ADD KEY k (i)"));
    assert!(defer_indexes("t", &format!("{ddl} COMMENT='abc'")).is_none());
}

// Keep SQL verbatim between top-level commas. Names, strings, multiline
// definitions and nested expressions cannot be mistaken for constraints.
pub fn separate_foreign_keys(ddl: &str) -> Option<(String, Vec<String>)> {
    let tokens = definition::tokens(ddl, true).ok()?;
    let mut depth = 0usize;
    let mut start = 0;
    let mut open = 0;
    let mut keep = vec![];
    let mut keys = vec![];
    for (i, &t) in tokens.iter().enumerate() {
        if t == "(" {
            depth += 1;
            if depth == 1 {
                open = t.as_ptr() as usize - ddl.as_ptr() as usize + 1;
                start = i + 1;
            }
        } else if depth == 1 && matches!(t, "," | ")") {
            let fields = tokens.get(start..i)?;
            if fields.is_empty() {
                return None;
            }
            // All tokens borrow from the same original string.
            let a = tokens[start - 1].as_ptr() as usize - ddl.as_ptr() as usize + 1;
            let b = t.as_ptr() as usize - ddl.as_ptr() as usize;
            let raw = ddl.get(a..b)?;
            if matches!(fields, ["CONSTRAINT", _, "FOREIGN", "KEY", ..]) {
                if !fields.contains(&"REFERENCES") {
                    return None;
                }
                keys.push(raw.trim().to_owned());
            } else {
                if fields.windows(2).any(|w| w == ["FOREIGN", "KEY"]) {
                    return None;
                }
                keep.push(raw);
            }
            if t == ")" {
                if keys.is_empty() || keep.is_empty() {
                    return None;
                }
                let mut out = String::from(&ddl[..open]);
                out.push_str(keep.join(",").trim_end());
                out.push('\n');
                out.push_str(&ddl[b..]);
                return Some((out, keys));
            }
            start = i + 1;
        } else if t == ")" {
            depth = depth.checked_sub(1)?;
        }
    }
    None
}

#[test]
fn separate_only_canonical_foreign_keys() {
    let ddl="CREATE TABLE child (\n  a int,\n  KEY fk (a),\n  CONSTRAINT fk FOREIGN KEY (a) REFERENCES parent (id) ON DELETE CASCADE\n) ENGINE=InnoDB";
    let (base, keys) = separate_foreign_keys(ddl).unwrap();
    assert!(base.contains("KEY fk (a)\n) ENGINE"));
    assert_eq!(
        keys,
        ["CONSTRAINT fk FOREIGN KEY (a) REFERENCES parent (id) ON DELETE CASCADE"]
    );
    let (continued, keys) =
        separate_foreign_keys(&ddl.replace(" REFERENCES ", "\n REFERENCES ")).unwrap();
    assert_eq!(continued, base);
    assert_eq!(
        keys[0],
        "CONSTRAINT fk FOREIGN KEY (a)\n REFERENCES parent (id) ON DELETE CASCADE"
    );
    let (with_comment, keys) = separate_foreign_keys(&format!("{ddl} COMMENT='x'")).unwrap();
    assert!(with_comment.ends_with("COMMENT='x'") && keys.len() == 1);
    let (multiline, _) = separate_foreign_keys(&format!("{ddl} COMMENT='x\ny'")).unwrap();
    assert!(multiline.ends_with("COMMENT='x\ny'"));
    assert!(separate_foreign_keys(&format!("{ddl} COMMENT='unterminated")).is_none());
}

// MySQL has no per-index WITH options. Translate only the exact native
// defaults from SHOW CREATE. Keep custom settings visible as errors.
pub fn mysql_table_ddl(ddl: &str) -> String {
    const DEFAULTS: &str =
        " WITH (min_token_size=3, max_token_size=84, positions=1, position_gap=100, stopwords=1)";
    if !ddl.contains(DEFAULTS) || !safe_ddl_lines(ddl) {
        return ddl.to_owned();
    }
    ddl.split('\n')
        .map(|line| {
            if line.starts_with("  FULLTEXT KEY ") && line.trim_end_matches(',').ends_with(DEFAULTS)
            {
                eprintln!("restoring FULLTEXT with target engine tokenizer defaults");
                let suffix = if line.ends_with(',') { "," } else { "" };
                format!(
                    "{}{suffix}",
                    line.trim_end_matches(',').strip_suffix(DEFAULTS).unwrap()
                )
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// Only match canonical clauses that start outside every quoted identifier,
// string, and comment. Reject any ambiguous multiline definition.
fn safe_ddl_lines(sql: &str) -> bool {
    sql.lines().all(|line| {
        let mut bytes = line.bytes().peekable();
        let mut quote = None;
        while let Some(c) = bytes.next() {
            if let Some(q) = quote {
                if c == q {
                    if bytes.peek() == Some(&q) {
                        bytes.next();
                    } else {
                        quote = None;
                    }
                } else if c == b'\\' && q != 96 && bytes.next().is_none() {
                    return false;
                }
            } else if matches!(c, 39 | 34 | 96) {
                quote = Some(c)
            } else if c == b'#' || c == b'-' && bytes.peek() == Some(&b'-') {
                return false;
            } else if c == b'/' && bytes.peek() == Some(&b'*') {
                if bytes.next() != Some(b'*') || bytes.next() != Some(b'!') {
                    return false;
                }
                loop {
                    match bytes.next() {
                        Some(b'*') if bytes.peek() == Some(&b'/') => {
                            bytes.next();
                            break;
                        }
                        Some(_) => (),
                        None => return false,
                    }
                }
            }
        }
        quote.is_none()
    })
}

#[test]
fn float_projection_preserves_declared_type_and_escapes_name() {
    for ty in ["float", "FLOAT UNSIGNED", "float(10,2)"] {
        let c = Column {
            name: "x\x60y".into(),
            sql_type: ty.into(),
            binary: false,
            charset: None,
        };
        assert_eq!(c.projection(), "CAST(\x60x\x60\x60y\x60 AS DOUBLE)");
        assert_eq!(c.sql_type, ty);
    }
}
