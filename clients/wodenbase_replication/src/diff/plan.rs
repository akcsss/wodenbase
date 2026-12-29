use super::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};

// An index with nullable columns cannot identify duplicates containing
// NULL. Require the same complete unique key on both servers.
fn keys(
    indexes: &[schema::KeyPart],
    not_null: &HashSet<(String, String)>,
    table: &str,
) -> Vec<Vec<String>> {
    let mut groups = BTreeMap::<&str, Vec<&schema::KeyPart>>::new();
    for key in indexes {
        if key.3 == 0 {
            groups.entry(&key.0).or_default().push(key);
        }
    }
    let mut candidates = Vec::new();
    for (index, parts) in groups {
        let Some(names) = parts
            .iter()
            .map(|p| p.2.clone())
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        if index == "PRIMARY" {
            candidates.insert(0, names);
        } else if names
            .iter()
            .all(|n| not_null.contains(&(table.to_owned(), n.clone())))
        {
            candidates.push(names);
        }
    }
    candidates
}

fn not_null(c: &mut Conn, db: &str) -> Result<HashSet<(String, String)>> {
    Ok(c.query::<(String,String),_>(format!(
        "SELECT TABLE_NAME,COLUMN_NAME FROM information_schema.columns WHERE TABLE_SCHEMA={} AND IS_NULLABLE='NO'",lit(db)
    ))?.into_iter().collect())
}

pub(super) fn build(
    a: &mut Conn,
    b: &mut Conn,
    source: &Config,
    target: &Config,
    copied: Option<Copied<'_>>,
    report: &mut Report<'_>,
) -> Result<Vec<Plan>> {
    let db = &source.database;
    a.query_drop(format!("USE {}", ident(db)))?;
    let src: String = a
        .query_first("SELECT DATABASE()")?
        .context("no source database")?;
    let dst = src.to_ascii_lowercase();
    b.query_drop(format!("USE {}", ident(&dst)))?;
    let version: String = b
        .query_first("SELECT VERSION()")?
        .context("unknown target")?;
    ensure!(
        version.to_ascii_lowercase().contains("wodenbase"),
        "diff requires a Wodenbase target"
    );
    let mut selected = BTreeMap::new();
    for name in schema::table_names(a, &src)? {
        let folded = name.to_ascii_lowercase();
        ensure!(
            selected.insert(folded, name).is_none(),
            "source table names collide on target in {src}"
        );
    }
    let mut other: BTreeSet<_> = schema::table_names(b, &dst)?.into_iter().collect();
    let mut estimates: BTreeMap<String, Option<u64>> = a
        .query::<(String, Option<u64>), _>(format!(
            "SELECT TABLE_NAME,TABLE_ROWS FROM information_schema.tables WHERE TABLE_SCHEMA={}",
            lit(&src)
        ))?
        .into_iter()
        .collect();
    let mut transferred = BTreeMap::new();
    if let Some((m, counts)) = copied {
        for (t, &n) in m.tables.iter().zip(counts) {
            transferred.insert(t.name.clone(), n);
        }
        selected.retain(|n, _| transferred.contains_key(n));
        other.retain(|n| transferred.contains_key(n));
        for name in transferred
            .keys()
            .filter(|name| !selected.contains_key(*name))
        {
            other.remove(name);
            report.issue(&src, name, "SOURCE_TABLE_DISAPPEARED")?;
        }
    } else if !target.tables.is_empty() {
        let requested: BTreeSet<_> = target
            .tables
            .iter()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        for name in &requested {
            ensure!(
                selected.contains_key(name) || other.contains(name),
                "unknown table {src}.{name}"
            );
        }
        selected.retain(|n, _| requested.contains(n));
        other.retain(|n| requested.contains(n));
    }
    let mut left = schema::schema_columns(a, &src)?;
    let mut right = schema::schema_columns(b, &dst)?;
    let mut indexes = schema::indexes(a, &src)?;
    let target_indexes = schema::indexes(b, &dst)?;
    let source_nn = not_null(a, &src)?;
    let target_nn = not_null(b, &dst)?;
    let mut plans = Vec::new();
    for (name, original) in selected {
        if !other.remove(&name) {
            report.issue(&src, &original, "MISSING_TABLE")?;
            continue;
        }
        let cols = schema::parse_columns(&original, left.remove(&original).unwrap_or_default())?;
        let target_cols = schema::parse_columns(&name, right.remove(&name).unwrap_or_default())?;
        if cols.writable != target_cols.writable || cols.generated != target_cols.generated {
            report.issue(&src, &original, "COLUMN_MISMATCH")?;
            continue;
        }
        let indexes = indexes.remove(&original).unwrap_or_default();
        let available = keys(
            target_indexes
                .get(&name)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            &target_nn,
            &name,
        );
        let common = keys(&indexes, &source_nn, &original)
            .into_iter()
            .find(|k| available.contains(k))
            .unwrap_or_default();
        let transferred = transferred.get(&name).copied();
        let estimate = transferred
            .map(|c| c.0)
            .or_else(|| estimates.remove(&original).flatten())
            .unwrap_or(0);
        let mut table = Table {
            name: original.clone(),
            source_name: None,
            columns: cols.writable,
            generated: cols.generated,
            indexes,
            rows: estimate,
            split_key: None,
            ddl: Default::default(),
            parents: vec![],
            json_paths: Default::default(),
            json_checksum: None,
        };
        if source.json_mode.unwrap_or_default() == config::JsonMode::Typed {
            table.json_paths = json::discover_live(a, b, &table, &name)?;
        }
        let key = common
            .iter()
            .map(|n| {
                table
                    .read_columns()
                    .position(|c| &c.name == n)
                    .context("key column not visible")
            })
            .collect::<Result<Vec<_>>>()?;
        let ranges = Ranges::plan(a, &table, &key)?;
        table.name = name;
        table.source_name = Some(original);
        plans.push(Plan {
            table,
            source_db: src.clone(),
            target_db: dst.clone(),
            key,
            ranges,
            transferred,
        });
    }
    for t in other {
        report.issue(&dst, &t, "EXTRA_TABLE")?;
    }
    plans.sort_by_key(|p| std::cmp::Reverse(p.table.rows));
    Ok(plans)
}

#[test]
fn key_selection_skips_nullable_and_expression_indexes() {
    let indexes = [
        ("a".into(), 1, Some("optional".into()), 0),
        ("b".into(), 1, Some("id".into()), 0),
        ("b".into(), 2, None, 0),
        ("c".into(), 1, Some("id".into()), 0),
        ("PRIMARY".into(), 1, Some("tenant".into()), 0),
        ("PRIMARY".into(), 2, Some("seq".into()), 0),
    ];
    let nn = HashSet::from([("t".to_string(), "id".to_string())]);
    assert_eq!(
        keys(&indexes, &nn, "t"),
        [vec!["tenant", "seq"], vec!["id"]]
    );
}
