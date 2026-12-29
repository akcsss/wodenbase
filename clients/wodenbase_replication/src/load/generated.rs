//! Before changing existing data, evaluate incoming rows in a session-local
//! table. A stored expression can have been materialized under a different
//! SQL mode, even if the current SHOW CREATE statements match exactly.
//! Temporal defaults need the same check even when a table has no rows.
//! In particular, a Wodenbase TIMESTAMP can exceed the MySQL UTC range.
use super::*;

fn probe_sql(name: &str, ddl: &str, info: &collation::Collations) -> Result<String> {
    let tokens = definition::tokens(ddl, true)?;
    let mut columns = vec![];
    for clause in definition::clauses(&tokens)? {
        let Some(first) = clause.first().filter(|v| v.starts_with(char::from(96))) else {
            continue;
        };
        let last = clause.last().context("incomplete column clause")?;
        // Preserve expressions and quoted literals verbatim. No keys,
        // constraints, partitions or table counters are needed for the probe.
        let offset = |token: &str| token.as_ptr() as usize - ddl.as_ptr() as usize;
        let start = offset(first);
        let end = offset(last) + last.len();
        let mut column = ddl[start..end].to_owned();
        if let Some(word) = clause.iter().find(|&&v| v == "AUTO_INCREMENT") {
            let pos = offset(word) - start;
            column.replace_range(pos..pos + word.len(), "");
        }
        columns.push(column);
    }
    ensure!(!columns.is_empty(), "no columns for calculation check");
    let mut create = format!(
        "CREATE TEMPORARY TABLE {} ({})",
        ident(name),
        columns.join(",")
    );
    if let Some(collation) = info.table_default(&tokens)? {
        let resolved = wodenbase_charset::resolve_collation(&collation)?;
        create.push_str(&format!(
            " DEFAULT CHARACTER SET {} COLLATE {}",
            resolved.charset, resolved.name
        ));
    }
    Ok(create)
}

pub(super) fn preflight(c: &mut Conn, p: &Restore<'_>, protect_group: bool) -> Result<()> {
    let mut candidates =
        p.m.tables
            .iter()
            .enumerate()
            .filter(|(i, t)| {
                if p.pre.skip.contains(i) {
                    return false;
                }
                // The MySQL timestamp range also matters on a fresh restore.
                if !protect_group {
                    return !p.is_wb && t.has_timestamp();
                }
                t.has_calendar()
                    || t.has_timestamp()
                    || (t.rows > 0
                        && (!t.generated.is_empty()
                            // Text mode omits path metadata but can still
                            // change a JSON value when the target parses it.
                            || t.read_columns().any(schema::Column::json)
                            || t.has_encoded_text()))
            })
            .peekable();
    if candidates.peek().is_none() {
        return Ok(());
    }
    let db = &p.m.database;
    c.query_drop(format!("USE {}", ident(db)))?;
    let info = collation::Collations::read(c, db)?;
    let mut files = vec![vec![]; p.m.tables.len()];
    for part in &p.m.parts {
        files[part.table].push(part);
    }
    for (i, t) in candidates {
        let kind = if t.has_encoded_text() {
            "text encoding"
        } else if !t.generated.is_empty() {
            "generated column"
        } else if !t.json_paths.is_empty() {
            "typed JSON"
        } else if t.read_columns().any(schema::Column::json) {
            "text JSON"
        } else {
            "temporal"
        };
        let details = if t.has_encoded_text() {
            let mut names = t
                .read_columns()
                .filter(|c| c.encoded_text())
                .filter_map(|c| c.charset.as_deref())
                .collect::<Vec<_>>();
            names.sort_unstable();
            names.dedup();
            format!(
                "native bytes or decoded text may differ for {}",
                names.join(", ")
            )
        } else {
            "input and calculated values do not reproduce the original row digest".to_owned()
        };
        let mut probe = t.clone();
        probe.name = format!("__wr_generated_{}_{}", std::process::id(), i);
        let sql = probe_sql(&probe.name, &t.ddl.statement(&p.cfg.dir)?, &info)?;
        with_calendar(c, t, |c| {
            if files[i].is_empty() {
                checked(c, &sql)
                    .with_context(|| format!("checking temporal defaults of {db}.{}", t.name))?;
                c.query_drop(format!("DROP TEMPORARY TABLE {}", ident(&probe.name)))?;
            }
            for part in &files[i] {
                checked(c, &sql).with_context(|| {
                    format!(
                        "creating temporary table for {kind} checks of {db}.{}",
                        t.name
                    )
                })?;
                let result = (|| -> Result<()> {
                    let n = data::insert_file_named(
                        c,
                        &probe,
                        p.m.format,
                        part.file.open(&p.cfg.dir)?,
                        t.file_name(),
                    )?;
                    ensure!(
                        n == part.rows,
                        "unexpected staging row count for {}",
                        part.file.path
                    );
                    let actual = scan(c, db, &probe)?;
                    ensure!(
                        actual == (part.rows, part.digest),
                        "{kind} preflight mismatch on {db}.{} in {}: {details}; existing data preserved",
                        t.name, part.file.path
                    );
                    Ok(())
                })();
                let cleanup = c.query_drop(format!("DROP TEMPORARY TABLE {}", ident(&probe.name)));
                result.with_context(|| format!("checking {kind} values of {db}.{}", t.name))?;
                cleanup.context("dropping preflight temporary table")?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn probe_preserves_column_sql_only() -> Result<()> {
    let ddl="CREATE TABLE `t` (\n `id` int NOT NULL AUTO_INCREMENT,\n `v` varchar(30) GENERATED ALWAYS AS (concat('a, AUTO_INCREMENT',`id`)) VIRTUAL,\n PRIMARY KEY (id), KEY k (v), CONSTRAINT fk FOREIGN KEY(id) REFERENCES other(id)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin PARTITION BY HASH(id) PARTITIONS 2";
    let sql = probe_sql("check", ddl, &Default::default())?;
    assert_eq!(sql, "CREATE TEMPORARY TABLE `check` (`id` int NOT NULL ,`v` varchar(30) GENERATED ALWAYS AS (concat('a, AUTO_INCREMENT',`id`)) VIRTUAL) DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_bin");
    Ok(())
}
