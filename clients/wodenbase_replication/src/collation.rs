//! Compare effective collations, not just the presence of optional COLLATE
//! clauses. The two engines render default column collations differently.
use super::*;
use definition::{clauses, identifier, tokens};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Collations {
    defaults: BTreeMap<String, String>,
    tables: BTreeMap<String, String>,
    columns: BTreeMap<(String, String), String>,
}

impl Collations {
    pub fn defaults(c: &mut Conn) -> Result<Self> {
        let defaults=c.query::<(String,String),_>(
            "SELECT CHARACTER_SET_NAME,DEFAULT_COLLATE_NAME FROM information_schema.character_sets"
        )?.into_iter().collect();
        Ok(Self {
            defaults,
            ..Default::default()
        })
    }
    pub fn read(c: &mut Conn, db: &str) -> Result<Self> {
        let defaults = Self::defaults(c)?.defaults;
        let tables = c
            .query::<(String, String), _>(format!(
                "SELECT TABLE_NAME,TABLE_COLLATION FROM information_schema.tables
             WHERE TABLE_SCHEMA={} AND TABLE_TYPE='BASE TABLE' AND TABLE_COLLATION IS NOT NULL",
                lit(db)
            ))?
            .into_iter()
            .collect();
        let columns = c
            .query::<(String, String, String), _>(format!(
                "SELECT TABLE_NAME,COLUMN_NAME,COLLATION_NAME FROM information_schema.columns
             WHERE TABLE_SCHEMA={} AND COLLATION_NAME IS NOT NULL",
                lit(db)
            ))?
            .into_iter()
            .map(|(t, col, value)| ((t, col), value))
            .collect();
        Ok(Self {
            defaults,
            tables,
            columns,
        })
    }

    fn explicit(&self, words: &[&str]) -> Result<Option<String>> {
        let mut charset = None;
        let mut depth = 0;
        for (i, &s) in words.iter().enumerate() {
            match s {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ if depth != 0 => continue,
                "CHARSET" | "COLLATE" | "CHARACTER" => {
                    let mut next = i + 1;
                    if s == "CHARACTER" {
                        if words.get(next) != Some(&"SET") {
                            continue;
                        }
                        next += 1;
                    }
                    if words.get(next) == Some(&"=") {
                        next += 1
                    }
                    let name = identifier(
                        words
                            .get(next)
                            .context("missing collation or character set")?,
                    )?
                    .to_ascii_lowercase();
                    if s == "COLLATE" {
                        return Ok(Some(name));
                    }
                    charset = Some(name);
                }
                "PARTITION" => break,
                _ => (),
            }
        }
        charset
            .map(|name| {
                self.defaults
                    .get(&name)
                    .cloned()
                    .with_context(|| format!("unknown character set {name}"))
            })
            .transpose()
    }

    pub fn database_default(&self, sql: &str) -> Result<String> {
        let raw = tokens(sql, true)?;
        let mut clauses = vec![];
        for token in raw {
            if let Some(inner) = token.strip_prefix("/*!").and_then(|s| s.strip_suffix("*/")) {
                clauses.extend(tokens(
                    inner.trim_start_matches(|c: char| c.is_ascii_digit()),
                    true,
                )?);
            } else {
                clauses.push(token)
            }
        }
        self.explicit(&clauses)?
            .context("missing database charset in SHOW CREATE")
    }
    pub fn database(&self, c: &mut Conn, db: &str, sql: &str) -> Result<()> {
        let expected = self.database_default(sql)?;
        let actual=c.query_first::<String,_>(format!(
            "SELECT DEFAULT_COLLATION_NAME FROM information_schema.schemata WHERE SCHEMA_NAME={}",lit(db)))?.context("missing target database")?;
        ensure!(
            expected == actual,
            "database collation mismatch: {db} expected {expected}, found {actual}"
        );
        Ok(())
    }

    pub fn table_default(&self, raw: &[&str]) -> Result<Option<String>> {
        let start = raw
            .iter()
            .position(|&x| x == "(")
            .context("missing table columns")?;
        let end = start + definition::parens_end(&raw[start..])?;
        self.explicit(&raw[end..])
    }
    pub fn text_collations(&self, raw: &[&str]) -> Result<BTreeMap<String, String>> {
        let Some(default) = self.table_default(raw)? else {
            return Ok(BTreeMap::new());
        };
        self.column_collations(raw, default)
    }

    pub fn column_collations(
        &self,
        raw: &[&str],
        default: String,
    ) -> Result<BTreeMap<String, String>> {
        let mut result = BTreeMap::new();
        for column in clauses(raw)? {
            let [name, ty, ..] = column.as_slice() else {
                continue;
            };
            if name.starts_with(char::from(96))
                && matches!(
                    ty.to_ascii_lowercase().as_str(),
                    "varchar"
                        | "char"
                        | "tinytext"
                        | "text"
                        | "mediumtext"
                        | "longtext"
                        | "enum"
                        | "set"
                )
            {
                result.insert(
                    identifier(name)?,
                    self.explicit(&column)?.unwrap_or_else(|| default.clone()),
                );
            }
        }
        Ok(result)
    }

    pub fn table(&self, table: &str, sql: &str) -> Result<()> {
        let raw = tokens(sql, true)?;
        let Some(default) = self.table_default(&raw)? else {
            return Ok(());
        };
        ensure!(
            self.tables.get(table) == Some(&default),
            "table collation mismatch: {table} expected {default}"
        );
        for (name, expected) in self.text_collations(&raw)? {
            let found = self.columns.get(&(table.to_owned(), name.clone()));
            ensure!(
                found == Some(&expected),
                "column collation mismatch: {table}.{name} expected {expected}, found {found:?}"
            );
        }
        Ok(())
    }
}

#[test]
fn inherited_and_explicit_foreign_key_collations() -> Result<()> {
    let mut info = Collations::default();
    info.defaults
        .insert("latin1".into(), "latin1_swedish_ci".into());
    let raw = tokens(
        "CREATE TABLE `c` (
        `k` varchar(10), `v` char(4) CHARACTER SET latin1,
        `m` varchar(10) COLLATE utf8mb4_bin, `b` varbinary(10)
    )",
        true,
    )?;
    let found = info.column_collations(&raw, "utf8mb4_0900_ai_ci".into())?;
    assert_eq!(found["k"], "utf8mb4_0900_ai_ci");
    assert_eq!(found["v"], "latin1_swedish_ci");
    assert_eq!(found["m"], "utf8mb4_bin");
    assert!(!found.contains_key("b"));
    Ok(())
}

#[test]
fn effective_collation_excludes_inner_expressions() -> Result<()> {
    let mut info = Collations::default();
    info.defaults
        .insert("latin1".into(), "latin1_swedish_ci".into());
    for (sql, expected) in [
        ("DEFAULT CHARSET=latin1", "latin1_swedish_ci"),
        ("CHARACTER SET latin1 COLLATE latin1_bin", "latin1_bin"),
        (
            "DEFAULT CHARSET=latin1 PARTITION BY HASH(x COLLATE latin1_bin)",
            "latin1_swedish_ci",
        ),
        (
            "CHARACTER SET latin1 DEFAULT (x COLLATE latin1_bin)",
            "latin1_swedish_ci",
        ),
    ] {
        assert_eq!(
            info.explicit(&tokens(sql, true)?)?.as_deref(),
            Some(expected)
        );
    }
    assert!(info
        .explicit(&tokens("CHARACTER SET unknown_cs", true)?)
        .is_err());
    Ok(())
}
