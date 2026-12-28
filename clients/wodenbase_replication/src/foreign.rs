//! Verify outgoing constraints against both SHOW CREATE and live metadata.
//! Only dependencies inside the selected schema participate in scheduling.
use super::*;
use definition::{clauses, identifier, tokens};
use schema::Table;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use storage::Manifest;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ForeignKey {
    pub database: String,
    pub parent: String,
    columns: Vec<(String, String)>,
    on_delete: String,
    on_update: String,
}

pub type Keys = BTreeMap<String, ForeignKey>;

fn take<'a>(input: &mut &[&'a str]) -> Result<&'a str> {
    let (&token, tail) = input.split_first().context("incomplete foreign key")?;
    *input = tail;
    Ok(token)
}

fn columns(input: &mut &[&str]) -> Result<Vec<String>> {
    ensure!(take(input)? == "(", "missing key column list");
    let mut result = vec![];
    loop {
        result.push(identifier(take(input)?)?);
        match take(input)? {
            ")" => return Ok(result),
            "," => (),
            _ => bail!("invalid key column list"),
        }
    }
}

pub fn parse(db: &str, ddl: &str) -> Result<Keys> {
    let mut result = Keys::new();
    if !ddl.contains("FOREIGN") {
        return Ok(result);
    }
    for clause in clauses(&tokens(ddl, true)?)? {
        let ["CONSTRAINT", name, "FOREIGN", "KEY", rest @ ..] = clause.as_slice() else {
            continue;
        };
        let mut rest = rest;
        let name = identifier(name)?;
        let child = columns(&mut rest)?;
        ensure!(take(&mut rest)? == "REFERENCES", "missing REFERENCES");
        let first = identifier(take(&mut rest)?)?;
        let (database, parent) = if rest.first() == Some(&".") {
            rest = &rest[1..];
            (first, identifier(take(&mut rest)?)?)
        } else {
            (db.to_owned(), first)
        };
        let referenced = columns(&mut rest)?;
        ensure!(
            child.len() == referenced.len(),
            "foreign key column count mismatch"
        );
        let mut key = ForeignKey {
            database,
            parent,
            columns: child.into_iter().zip(referenced).collect(),
            on_delete: "NO ACTION".into(),
            on_update: "NO ACTION".into(),
        };
        while !rest.is_empty() {
            ensure!(take(&mut rest)? == "ON", "unexpected foreign key option");
            let op = take(&mut rest)?;
            let rule = match take(&mut rest)? {
                action @ ("CASCADE" | "RESTRICT") => action.to_owned(),
                "SET" if take(&mut rest)? == "NULL" => "SET NULL".into(),
                "NO" if take(&mut rest)? == "ACTION" => "NO ACTION".into(),
                _ => bail!("unknown foreign key action"),
            };
            match op {
                "DELETE" => key.on_delete = rule,
                "UPDATE" => key.on_update = rule,
                _ => bail!("unexpected foreign key operation"),
            }
        }
        ensure!(
            result.insert(name, key).is_none(),
            "duplicate foreign key name"
        );
    }
    Ok(result)
}

pub fn bound(m: &Manifest, ddl: &str) -> Result<Keys> {
    let mut keys = parse(&m.database, ddl)?;
    for key in keys.values_mut() {
        m.target.relation(&mut key.database);
        m.target.relation(&mut key.parent);
    }
    Ok(keys)
}

pub fn inventory(c: &mut Conn, db: &str) -> Result<BTreeMap<String, Keys>> {
    let mut result = BTreeMap::<String, Keys>::new();
    let query = format!(
        "SELECT k.TABLE_NAME,k.CONSTRAINT_NAME,k.ORDINAL_POSITION,k.COLUMN_NAME,
                k.REFERENCED_TABLE_SCHEMA,k.REFERENCED_TABLE_NAME,k.REFERENCED_COLUMN_NAME,
                r.DELETE_RULE,r.UPDATE_RULE
         FROM information_schema.key_column_usage k
         LEFT JOIN information_schema.referential_constraints r
           ON k.CONSTRAINT_SCHEMA=r.CONSTRAINT_SCHEMA AND k.CONSTRAINT_NAME=r.CONSTRAINT_NAME
           AND k.TABLE_NAME=r.TABLE_NAME
         WHERE k.TABLE_SCHEMA={} AND k.REFERENCED_TABLE_NAME IS NOT NULL
         ORDER BY k.TABLE_NAME,k.CONSTRAINT_NAME,k.ORDINAL_POSITION",
        lit(db)
    );
    for row in c.query_iter(query)? {
        let (table, name, pos, child, schema, parent, column, delete, update): (
            String,
            String,
            u64,
            String,
            String,
            String,
            String,
            String,
            String,
        ) = mysql::from_row_opt(row?)?;
        let key = result
            .entry(table)
            .or_default()
            .entry(name)
            .or_insert_with(|| ForeignKey {
                database: schema,
                parent,
                on_delete: delete,
                on_update: update,
                ..ForeignKey::default()
            });
        ensure!(
            pos == key.columns.len() as u64 + 1,
            "foreign key metadata is incomplete"
        );
        key.columns.push((child, column));
    }
    Ok(result)
}

pub fn internal(keys: &Keys, db: &str) -> Vec<String> {
    keys.values()
        .filter(|k| k.database == db)
        .map(|k| &k.parent)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

struct Parent {
    types: BTreeMap<String, String>,
    collations: BTreeMap<String, String>,
    indexes: BTreeMap<String, Vec<Option<String>>>,
}

fn parent_info(c: &mut Conn, db: &str, table: &str) -> Result<Parent> {
    let filter = format!("TABLE_SCHEMA={} AND TABLE_NAME={}", lit(db), lit(table));
    let mut types = BTreeMap::new();
    let mut collations = BTreeMap::new();
    for (name, ty, collation) in c.query::<(String, String, Option<String>), _>(format!(
        "SELECT COLUMN_NAME,COLUMN_TYPE,COLLATION_NAME FROM information_schema.columns WHERE {filter}"
    ))? {
        if let Some(value) = collation {
            collations.insert(name.clone(), value);
        }
        types.insert(name, ty);
    }
    ensure!(
        !types.is_empty(),
        "missing external parent {db}.{table} or insufficient metadata access"
    );
    let mut indexes = BTreeMap::<String, Vec<Option<String>>>::new();
    for row in c.query_iter(format!(
        "SELECT INDEX_NAME,COLUMN_NAME,SUB_PART FROM information_schema.statistics
        WHERE {filter} AND INDEX_TYPE='BTREE' ORDER BY INDEX_NAME,SEQ_IN_INDEX"
    ))? {
        let (index, col, prefix): (String, Option<String>, Option<u64>) =
            mysql::from_row_opt(row?)?;
        indexes
            .entry(index)
            .or_default()
            .push(if prefix.is_none() { col } else { None });
    }
    Ok(Parent {
        types,
        indexes,
        collations,
    })
}

fn compatible(child: &str, parent: &str) -> bool {
    // Integer display width does not affect storage. InnoDB permits
    // different lengths for string columns of compatible types.
    let base = |s: &str| {
        s.split(['(', ' '])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let a = base(child);
    if a != base(parent) {
        return false;
    }
    match a.as_str() {
        "int" | "bigint" | "mediumint" | "smallint" | "tinyint" => {
            child.contains("unsigned") == parent.contains("unsigned")
        }
        "varchar" | "char" | "binary" | "varbinary" => true,
        _ => child == parent,
    }
}

fn validate_parent(
    t: &Table,
    key: &ForeignKey,
    parent: &Parent,
    child: &BTreeMap<String, String>,
) -> Result<()> {
    for (col, target) in &key.columns {
        let ty = parent
            .types
            .get(target)
            .with_context(|| format!("missing external column {target}"))?;
        let c = t
            .read_columns()
            .find(|c| c.name.eq_ignore_ascii_case(col))
            .with_context(|| format!("missing child column {col}"))?;
        ensure!(
            compatible(&c.sql_type, ty),
            "incompatible key columns {col} and {target}"
        );
        // A collation uniquely identifies its character set. COLUMN_TYPE
        // alone cannot distinguish two VARCHAR columns with different rules.
        if let Some(expected) = child.get(&c.name) {
            let actual = parent
                .collations
                .get(target)
                .with_context(|| format!("missing collation for parent column {target}"))?;
            ensure!(actual == expected,
                "foreign key collation mismatch: {}.{col} uses {expected}, {}.{}.{target} uses {actual}",
                t.name, key.database, key.parent);
        }
    }
    ensure!(
        parent
            .indexes
            .values()
            .any(|index| index.len() >= key.columns.len()
                && index
                    .iter()
                    .zip(&key.columns)
                    .all(|(actual, (_, expected))| actual.as_ref() == Some(expected))),
        "missing external parent index with matching leading columns"
    );
    Ok(())
}

pub type Members<'a> = BTreeMap<(&'a str, &'a str), (&'a Table, &'a Manifest, &'a Config)>;

fn planned_parent(t: &Table, collations: BTreeMap<String, String>) -> Parent {
    let types = t
        .read_columns()
        .map(|c| (c.name.clone(), c.sql_type.clone()))
        .collect();
    let mut indexes = BTreeMap::<String, Vec<Option<String>>>::new();
    for (name, _, col, _) in &t.indexes {
        indexes.entry(name.clone()).or_default().push(col.clone());
    }
    Parent {
        types,
        indexes,
        collations,
    }
}

fn effective_collations(
    info: &collation::Collations,
    m: &Manifest,
    cfg: &Config,
    ddl: &str,
) -> Result<BTreeMap<String, String>> {
    let raw = tokens(ddl, true)?;
    let default = match info.table_default(&raw)? {
        Some(v) => v,
        None => info.database_default(&m.create_db.statement(&cfg.dir)?)?,
    };
    info.column_collations(&raw, default)
}

pub fn preflight(
    c: &mut Conn,
    cfg: &Config,
    m: &Manifest,
    skip: &HashSet<usize>,
    existing: &BTreeSet<String>,
    members: &Members<'_>,
) -> Result<HashSet<usize>> {
    let mut external = HashSet::new();
    let mut cache = BTreeMap::new();
    let mut defaults = None;
    let retained: HashSet<_> = skip.iter().map(|&i| &m.tables[i].name).collect();
    let mut live = if !existing.is_empty()
        && matches!(
            cfg.existing,
            config::Existing::Append | config::Existing::Truncate
        ) {
        inventory(c, &m.database)?
    } else {
        BTreeMap::new()
    };
    for (i, t) in m
        .tables
        .iter()
        .enumerate()
        .filter(|(i, _)| !skip.contains(i))
    {
        let ddl = t.ddl.statement(&cfg.dir)?;
        let expected = bound(m, &ddl)?;
        let mut declared = t.parents.clone();
        declared.sort();
        declared.dedup();
        ensure!(
            declared == internal(&expected, &m.database),
            "manifest dependency mismatch: {}",
            t.name
        );
        if existing.contains(&t.name)
            && matches!(
                cfg.existing,
                config::Existing::Append | config::Existing::Truncate
            )
        {
            ensure!(
                expected == live.remove(&t.name).unwrap_or_default(),
                "foreign key dependency mismatch: {}",
                t.name
            );
        }
        let mut references = expected
            .iter()
            .filter(|(_, key)| key.database != m.database || retained.contains(&key.parent))
            .peekable();
        if references.peek().is_none() {
            continue;
        }
        if defaults.is_none() && m.target != names::Target::Wodenbase {
            defaults = Some(collation::Collations::defaults(c)?);
        }
        let child = if let Some(info) = &defaults {
            effective_collations(info, m, cfg, &ddl)?
        } else {
            BTreeMap::new()
        };
        for (name, key) in references {
            let id = (key.database.as_str(), key.parent.as_str());
            let entry = cache.entry((key.database.clone(), key.parent.clone()));
            let (parent, planned) = match entry {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let mut member = members.get(&id).copied();
                    if member.is_some() && cfg.existing == config::Existing::Skip
                        && c.query_first::<u8, _>(format!(
                            "SELECT 1 FROM information_schema.tables WHERE TABLE_SCHEMA={} AND TABLE_NAME={}",
                            lit(&key.database), lit(&key.parent)
                        ))?.is_some()
                    {
                        member = None;
                    }
                    let parent = if let Some((table, manifest, config)) = member {
                        let collations = if let Some(info) = &defaults {
                            effective_collations(
                                info,
                                manifest,
                                config,
                                &table.ddl.statement(&config.dir)?,
                            )?
                        } else {
                            BTreeMap::new()
                        };
                        planned_parent(table, collations)
                    } else {
                        parent_info(c, &key.database, &key.parent)?
                    };
                    e.insert((parent, member.is_some()))
                }
            };
            if !*planned {
                external.insert(i);
            }
            validate_parent(t, key, parent, &child).with_context(|| {
                format!(
                    "checking {}.{name} against {}.{}",
                    t.name, key.database, key.parent
                )
            })?;
        }
    }
    Ok(external)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_external_and_local_actions() -> Result<()> {
        let keys=parse("app", "CREATE TABLE `t` (
            `a` int, `b` int, `note` varchar(100) DEFAULT 'FOREIGN KEY (a,b)',
            CONSTRAINT `c,1` FOREIGN KEY (`a`, `b`) REFERENCES `bks`.`foo``bar` (`id`, `n`) ON DELETE SET NULL ON UPDATE CASCADE,
            CONSTRAINT `c2` FOREIGN KEY (`b`) REFERENCES `local` (`p`) ON UPDATE RESTRICT,
            CONSTRAINT `ok` CHECK ((a in (1,2)))
        ) ENGINE=InnoDB")?;
        assert_eq!(keys.len(), 2);
        assert_eq!(internal(&keys, "app"), ["local"]);
        let fk = &keys["c,1"];
        assert_eq!(fk.parent, "foo`bar");
        assert_eq!(
            fk.columns,
            [("a".into(), "id".into()), ("b".into(), "n".into())]
        );
        assert_eq!(fk.on_delete, "SET NULL");
        assert_eq!(fk.on_update, "CASCADE");
        assert_eq!(keys["c2"].on_delete, "NO ACTION");
        assert_eq!(keys["c2"].on_update, "RESTRICT");
        Ok(())
    }

    #[test]
    fn malformed_and_incompatible_external_keys() {
        assert!(parse(
            "x",
            "CREATE TABLE a (CONSTRAINT fk FOREIGN KEY (a,b) REFERENCES p (id))"
        )
        .is_err());
        assert!(parse(
            "x",
            "CREATE TABLE a (CONSTRAINT fk FOREIGN KEY (a) REFERENCES p (id) ON DELETE INVALID)"
        )
        .is_err());
        assert!(compatible("int(10) unsigned", "int unsigned"));
        assert!(!compatible("int", "int unsigned"));
        assert!(!compatible("bigint", "int"));
    }
}
