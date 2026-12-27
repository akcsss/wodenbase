//! ENUM ordinal zero and an empty SET member are invisible in display text.
//! Use the column type to choose the same numeric encoding in every format.
use super::*;
use schema::{Column, Table};

pub fn is_enum(c: &Column) -> bool {
    c.sql_type
        .get(..5)
        .is_some_and(|ty| ty.eq_ignore_ascii_case("enum("))
}

pub fn numeric(c: &Column) -> bool {
    is_enum(c)
        || c.sql_type
            .get(..4)
            .is_some_and(|ty| ty.eq_ignore_ascii_case("set("))
}

fn empty_member(c: &Column) -> Result<bool> {
    Ok(numeric(c) && definition::tokens(&c.sql_type, true)?.contains(&"''"))
}

// Check the server's actual behavior before DROP or TRUNCATE. Older
// implementations can lose a bit or use display text as a unique key.
pub fn check_target(c: &mut Conn, m: &storage::Manifest) -> Result<()> {
    let mut checked_set = false;
    let mut unique = [false; 2];
    for t in &m.tables {
        for col in t.read_columns() {
            if !empty_member(col)? {
                continue;
            }
            let is_set = !is_enum(col);
            let key = t.indexes.iter().find(|(_, _, field, non_unique)| {
                *non_unique == 0 && field.as_ref() == Some(&col.name)
            });
            if let Some((name, ..)) = key {
                if !unique[is_set as usize] {
                    probe(c,&m.database,is_set,true).with_context(||format!(
                        "cannot confirm distinct numeric keys for {}.{} index {} column {} with an empty member",
                        m.database,t.name,name,col.name))?;
                    unique[is_set as usize] = true;
                    checked_set |= is_set;
                }
            } else if is_set && !checked_set {
                probe(c, &m.database, true, false)?;
                checked_set = true;
            }
        }
    }
    Ok(())
}

fn probe(c: &mut Conn, db: &str, is_set: bool, unique: bool) -> Result<()> {
    c.query_drop(format!("USE {}", ident(db)))?;
    let name = ident(&format!("__wr_domain_probe_{}", std::process::id()));
    let ty = if is_set { "SET" } else { "ENUM" };
    let key = if unique { ", UNIQUE KEY wr_key(v)" } else { "" };
    checked(
        c,
        &format!("CREATE TEMPORARY TABLE {name} (id INT PRIMARY KEY,v {ty}('','x'){key})"),
    )
    .context("temporary table required to check target ENUM/SET support")?;
    let result = (|| -> Result<()> {
        let expected = if is_set {
            checked(
                c,
                &format!("INSERT INTO {name} VALUES (0,0),(1,1),(2,2),(3,3)"),
            )?;
            vec![0, 1, 2, 3]
        } else {
            execute_zero(
                c,
                &format!("INSERT IGNORE INTO {name} VALUES (0,0)"),
                &["Data truncated for column 'v' at row 1".into()],
            )?;
            checked(c, &format!("INSERT INTO {name} VALUES (1,1),(2,2)"))?;
            vec![0, 1, 2]
        };
        let actual: Vec<u64> = c.query(format!(
            "SELECT CAST(v AS UNSIGNED) FROM {name} ORDER BY id"
        ))?;
        ensure!(actual==expected,"target cannot preserve {ty} numeric values with an empty member; update Wodenbase before restoring");
        Ok(())
    })();
    c.query_drop(format!("DROP TEMPORARY TABLE {name}"))?;
    result
}

// Isolate the error sentinel so INSERT IGNORE cannot affect another row.
// Every diagnostic must identify precisely a requested zero ordinal.
pub fn insert_zero(c: &mut Conn, t: &Table, sql: &str) -> Result<u64> {
    ensure!(t.has_domains(), "unexpected INSERT IGNORE");
    let prefix = format!(
        "INSERT IGNORE INTO {} ({}) VALUES ",
        ident(&t.name),
        t.names()
    );
    let payload = sql
        .strip_prefix(&prefix)
        .context("unexpected zero ordinal statement")?;
    let tokens = definition::tokens(payload, true)?;
    ensure!(
        definition::parens_end(&tokens)? == tokens.len(),
        "expected one zero ordinal row"
    );
    let fields = definition::clauses(&tokens)?;
    ensure!(
        fields.len() == t.columns.len(),
        "invalid zero ordinal column count"
    );
    let expected = fields
        .iter()
        .zip(&t.columns)
        .filter(|(f, col)| is_enum(col) && f.as_slice() == ["0"])
        .map(|(_, col)| format!("Data truncated for column '{}' at row 1", col.name))
        .collect::<Vec<_>>();
    ensure!(!expected.is_empty(), "INSERT IGNORE without ENUM zero");
    execute_zero(c, sql, &expected)
}

fn execute_zero(c: &mut Conn, sql: &str, expected: &[String]) -> Result<u64> {
    c.query_drop(sql)?;
    let count = c.affected_rows();
    let warnings = c.warnings();
    let actual: Vec<(String, u16, String)> = c.query("SHOW WARNINGS")?;
    validate_zero(count, warnings, expected, actual)?;
    Ok(count)
}

fn validate_zero(
    count: u64,
    warnings: u16,
    expected: &[String],
    actual: Vec<(String, u16, String)>,
) -> Result<()> {
    let mut pending = expected.to_vec();
    ensure!(
        count == 1 && usize::from(warnings) == expected.len() && actual.len() == expected.len(),
        "unexpected ENUM zero result: affected={count}, warnings={actual:?}"
    );
    for (level, code, msg) in actual {
        let pos = pending
            .iter()
            .position(|e| e == &msg)
            .with_context(|| format!("unexpected ENUM zero diagnostic {level} {code}: {msg}"))?;
        ensure!(
            level == "Warning" && code == 1265,
            "unexpected ENUM zero diagnostic {level} {code}: {msg}"
        );
        pending.swap_remove(pos);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_member_has_token_boundaries() -> Result<()> {
        for (ty, expected) in [
            ("enum('x','')", true),
            ("SET('','x')", true),
            ("enum('x''y','0')", false),
            ("enum('a,b','''')", false),
            ("varchar(10)", false),
        ] {
            let c = Column {
                name: "c".into(),
                sql_type: ty.into(),
                binary: false,
                charset: None,
            };
            assert_eq!(empty_member(&c)?, expected, "{ty}");
        }
        Ok(())
    }
    #[test]
    fn only_exact_ordinal_zero_warnings_are_expected() {
        let expected = vec!["a".to_string(), "b".to_string()];
        let good = vec![
            ("Warning".into(), 1265, "b".into()),
            ("Warning".into(), 1265, "a".into()),
        ];
        assert!(validate_zero(1, 2, &expected, good.clone()).is_ok());
        assert!(validate_zero(0, 2, &expected, good.clone()).is_err());
        assert!(validate_zero(1, 3, &expected, good.clone()).is_err());
        for invalid in [
            ("Warning".into(), 1062, "a".into()),
            ("Warning".into(), 1265, "b".into()),
            ("Warning".into(), 1265, "x".into()),
        ] {
            assert!(validate_zero(1, 2, &expected, vec![good[0].clone(), invalid]).is_err());
        }
    }
}
