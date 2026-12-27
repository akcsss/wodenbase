//! Resolve static routine, trigger and event references from their bodies.
//! MySQL's VIEW_*_USAGE tables do not describe stored program statements.
use super::*;
mod prepared;

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Prepared {
    pub(super) fixed: usize,
    pub(super) unresolved: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    pub(super) kind: Kind,
    pub(super) name: String,
    pub(super) dependencies: Vec<Dependency>,
    pub(super) runtime_sql: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) prepared: Option<Prepared>,
}

pub(super) fn kind(name: &str) -> Option<Kind> {
    match name {
        "FUNCTION" => Some(Kind::Function),
        "PROCEDURE" => Some(Kind::Procedure),
        "EVENT" => Some(Kind::Event),
        "TRIGGER" => Some(Kind::Trigger),
        _ => None,
    }
}

#[derive(Default, Debug)]
struct References {
    relations: BTreeSet<(String, String)>,
    routines: BTreeSet<Key>,
    runtime_sql: bool,
    prepared: Prepared,
}

fn word(t: &[&str], i: usize, s: &str) -> bool {
    t.get(i).is_some_and(|item| item.eq_ignore_ascii_case(s))
}

fn identifier(s: &str, ansi: bool) -> Option<String> {
    if ansi && s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        return Some(s[1..s.len() - 1].replace("\"\"", "\""));
    }
    definition::identifier(s).ok()
}

fn object(t: &[&str], pos: usize, db: &str, ansi: bool) -> Option<(String, String, usize)> {
    let first = identifier(t.get(pos)?, ansi)?;
    if t.get(pos + 1) == Some(&".") {
        Some((first, identifier(t.get(pos + 2)?, ansi)?, pos + 3))
    } else {
        Some((db.to_owned(), first, pos + 1))
    }
}

fn skip(t: &[&str], mut i: usize, names: &[&str]) -> usize {
    while names.iter().any(|name| word(t, i, name)) {
        i += 1;
    }
    i
}

fn scan(
    body: &str,
    db: &str,
    mode: &str,
    local_functions: &BTreeSet<String>,
) -> Result<References> {
    scan_sql(body, db, mode, local_functions, true)
}

fn scan_sql(
    body: &str,
    db: &str,
    sql_mode: &str,
    local_functions: &BTreeSet<String>,
    outer: bool,
) -> Result<References> {
    let mode = |name: &str| sql_mode.split(',').any(|s| s.eq_ignore_ascii_case(name));
    let ansi = mode("ANSI_QUOTES");
    let tokens = definition::tokens(body, !mode("NO_BACKSLASH_ESCAPES"))?;
    // Ignore optimizer hints. Executable comments and SQL constructed by
    // the routine require review; never execute them during discovery.
    let mut refs = References::default();
    let t = tokens
        .into_iter()
        .filter(|s| {
            refs.runtime_sql |= s.starts_with("/*!");
            !s.starts_with("/*")
        })
        .collect::<Vec<_>>();
    let prepared = if outer && t.iter().any(|s| s.eq_ignore_ascii_case("PREPARE")) {
        prepared::texts(&t, ansi, !mode("NO_BACKSLASH_ESCAPES"), refs.runtime_sql)
    } else {
        BTreeMap::new()
    };
    let mut temporary = BTreeSet::new();
    let mut ctes = BTreeSet::new();
    let mut relation_tokens = BTreeSet::new();
    let mut depth = 0usize;
    let mut sources = BTreeSet::new();
    for (i, token) in t.iter().enumerate() {
        if *token == ";" {
            sources.clear();
            ctes.clear();
            continue;
        }
        if *token == "(" {
            depth += 1;
            continue;
        }
        if *token == ")" {
            sources.remove(&depth);
            depth = depth.saturating_sub(1);
            continue;
        }
        let prev = i
            .checked_sub(1)
            .and_then(|p| t.get(p))
            .copied()
            .unwrap_or("");
        let keyword = token.to_ascii_uppercase();
        match keyword.as_str() {
            "PREPARE" | "EXECUTE" => {
                refs.runtime_sql = true;
                if let Some(text) = prepared.get(&i) {
                    if let Some(text) = text {
                        let child = scan_sql(text, db, sql_mode, local_functions, false)
                            .context("reading fixed PREPARE text")?;
                        refs.relations.extend(
                            child
                                .relations
                                .into_iter()
                                .filter(|key| !temporary.contains(key)),
                        );
                        refs.routines.extend(child.routines);
                        refs.prepared.fixed += 1;
                    } else {
                        refs.prepared.unresolved += 1;
                    }
                }
            }
            "CREATE" | "DROP"
                if word(&t, i + 1, "TABLE")
                    || (word(&t, i + 1, "TEMPORARY") && word(&t, i + 2, "TABLE")) =>
            {
                let table = skip(&t, i + 1, &["TEMPORARY", "TABLE", "IF", "NOT", "EXISTS"]);
                if let Some((database, name, end)) = object(&t, table, db, ansi) {
                    relation_tokens.insert(end - 1);
                    if keyword == "CREATE" {
                        temporary.insert((database, name));
                    } else {
                        temporary.remove(&(database, name));
                    }
                }
                refs.runtime_sql = true;
            }
            "WITH" => {
                let mut pos = skip(&t, i + 1, &["RECURSIVE"]);
                while let Some(name) = t.get(pos).and_then(|s| identifier(s, ansi)) {
                    pos += 1;
                    if t.get(pos) == Some(&"(") {
                        pos += definition::parens_end(&t[pos..])?;
                    }
                    if !word(&t, pos, "AS") || t.get(pos + 1) != Some(&"(") {
                        break;
                    }
                    ctes.insert(name.to_ascii_lowercase());
                    pos += 1;
                    pos += definition::parens_end(&t[pos..])?;
                    if t.get(pos) != Some(&",") {
                        break;
                    }
                    pos += 1;
                }
            }
            "CALL" => {
                if let Some((database, name, end)) = object(&t, i + 1, db, ansi) {
                    relation_tokens.insert(end - 1);
                    refs.routines.insert(Key {
                        database,
                        name: name.to_ascii_lowercase(),
                        kind: Kind::Procedure,
                    });
                }
                continue;
            }
            "WHERE" | "SET" | "GROUP" | "HAVING" | "ORDER" | "LIMIT" | "UNION" | "RETURNING"
            | "VALUES" | "INTO" => {
                sources.remove(&depth);
            }
            _ => (),
        }
        let pos = match keyword.as_str() {
            // FROM in EXTRACT(), TRIM() and SUBSTRING() belongs to
            // the function, not a query block.
            "FROM" if i >= 2 && word(&t, i - 2, "PREPARE") => continue,
            "FROM" if depth > 0 && !query_from(&t, i) => continue,
            "FROM" | "JOIN" | "STRAIGHT_JOIN" => {
                sources.insert(depth);
                i + 1
            }
            "," if sources.contains(&depth) => i + 1,
            "UPDATE" if !prev.eq_ignore_ascii_case("KEY") && !prev.eq_ignore_ascii_case("FOR") => {
                sources.insert(depth);
                skip(&t, i + 1, &["LOW_PRIORITY", "IGNORE"])
            }
            "INSERT" | "REPLACE" if t.get(i + 1) != Some(&"(") => skip(
                &t,
                i + 1,
                &["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE", "INTO"],
            ),
            "TRUNCATE" => skip(&t, i + 1, &["TABLE"]),
            _ => continue,
        };
        if word(&t, pos, "DUAL") || word(&t, pos, "JSON_TABLE") || word(&t, pos, "LATERAL") {
            continue;
        }
        let Some((database, name, end)) = object(&t, pos, db, ansi) else {
            continue;
        };
        relation_tokens.insert(end - 1);
        if (end == pos + 1 && ctes.contains(&name.to_ascii_lowercase()))
            || temporary.contains(&(database.clone(), name.clone()))
        {
            continue;
        }
        if matches!(
            database.to_ascii_lowercase().as_str(),
            "mysql" | "sys" | "performance_schema" | "information_schema"
        ) {
            refs.runtime_sql = true;
            continue;
        }
        refs.relations.insert((database, name));
    }
    // Distinguish a qualified scalar function from INSERT INTO db.t(...),
    // and CALL db.p(...) from a same-named function.
    for (i, token) in t.iter().enumerate() {
        if t.get(i + 1) != Some(&"(") || relation_tokens.contains(&i) {
            continue;
        }
        let Some(name) = identifier(token, ansi).map(|s| s.to_ascii_lowercase()) else {
            continue;
        };
        let database = if i >= 2 && t[i - 1] == "." {
            let Some(schema) = identifier(t[i - 2], ansi) else {
                continue;
            };
            schema
        } else if local_functions.contains(&name) {
            db.to_owned()
        } else {
            continue;
        };
        refs.routines.insert(Key {
            database,
            name,
            kind: Kind::Function,
        });
    }
    Ok(refs)
}

fn query_from(t: &[&str], pos: usize) -> bool {
    let mut level = 0;
    for token in t[..pos].iter().rev() {
        match *token {
            ")" => level += 1,
            "(" if level == 0 => return false,
            "(" => level -= 1,
            s if level == 0 && s.eq_ignore_ascii_case("SELECT") => return true,
            _ => (),
        }
    }
    false
}

// Resolve unqualified calls against the source schema function list.
// Several routines in the same schema share this read-only catalog.
#[derive(Default)]
pub(super) struct Catalog {
    functions: BTreeMap<String, BTreeSet<String>>,
}

impl Catalog {
    pub(super) fn read(
        &mut self,
        c: &mut Conn,
        key: &Key,
        mode: &str,
        ddl: &str,
    ) -> Result<(BTreeSet<Key>, bool, Prepared)> {
        let db = lit(&key.database);
        let name = lit(&key.name);
        let body = definition::program_body(ddl, key.kind.sql(), mode)?;
        let mut owner = None;
        if key.kind == Kind::Trigger {
            let rows: Vec<(String, String, String)> = c.query(format!(
                "SELECT TRIGGER_NAME,EVENT_OBJECT_SCHEMA,EVENT_OBJECT_TABLE
                FROM information_schema.triggers WHERE TRIGGER_SCHEMA={db} AND TRIGGER_NAME={name}"
            ))?;
            let (_, schema, table) = rows
                .into_iter()
                .find(|(n, _, _)| n.eq_ignore_ascii_case(&key.name))
                .context("missing trigger owner")?;
            owner = Some((schema, table));
        }
        if !self.functions.contains_key(&key.database) {
            let functions = c
                .query::<String, _>(format!(
                    "SELECT ROUTINE_NAME FROM information_schema.routines
                 WHERE ROUTINE_SCHEMA={db} AND ROUTINE_TYPE='FUNCTION'"
                ))?
                .into_iter()
                .map(|s| s.to_ascii_lowercase())
                .collect();
            self.functions.insert(key.database.clone(), functions);
        }
        let mut refs = scan(body, &key.database, mode, &self.functions[&key.database])?;
        refs.relations.extend(owner);
        for (database, name) in refs.relations {
            refs.routines.insert(relation(c, database, name)?);
        }
        Ok((refs.routines, refs.runtime_sql, refs.prepared))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compound_program_refs_are_not_aliases_or_literals() -> Result<()> {
        let body = r#"BEGIN
        DECLARE v INT; SELECT EXTRACT(YEAR FROM d),TRIM('x' FROM col),SUBSTRING(s FROM 2) INTO v FROM `d`.`t` t JOIN q ON q.i=t.i;
        INSERT INTO d.out_t(c) VALUES(d.fn(NEW.id));
        UPDATE d.out_t SET c=UPPER(c) WHERE c IN (SELECT x FROM other.ids);
        CALL d.apply(NEW.id);
        SET v='CALL fake.p(); SELECT * FROM wrong.t';
        /* SELECT * FROM fake.rows */ SELECT LOCAL_FN(42);
        END"#;
        let refs = scan(body, "app", "", &BTreeSet::from(["local_fn".into()]))?;
        assert_eq!(
            refs.relations,
            BTreeSet::from([
                ("d".into(), "t".into()),
                ("app".into(), "q".into()),
                ("d".into(), "out_t".into()),
                ("other".into(), "ids".into())
            ])
        );
        assert_eq!(refs.routines.len(), 3);
        assert!(refs
            .routines
            .iter()
            .any(|k| k.kind == Kind::Procedure && k.name == "apply"));
        assert!(!refs.runtime_sql);
        Ok(())
    }

    #[test]
    fn qualified_temporary_names_and_post_drop_references() -> Result<()> {
        let body = "BEGIN CREATE TEMPORARY TABLE other.t(id INT); INSERT INTO other.t VALUES(1);
        DROP TEMPORARY TABLE other.t; SELECT id FROM other.t;
        PREPARE x FROM 'SELECT * FROM prepared_db.source_t'; END";
        let refs = scan(body, "app", "", &BTreeSet::new())?;
        assert_eq!(
            refs.relations,
            BTreeSet::from([
                ("other".into(), "t".into()),
                ("prepared_db".into(), "source_t".into())
            ])
        );
        assert!(refs.routines.is_empty() && refs.runtime_sql);
        Ok(())
    }

    #[test]
    fn fixed_prepared_bindings_use_the_original_sql_mode() -> Result<()> {
        let body = r#"BEGIN
        SET @db = '"Mixed"', @tbl := '"source"';
        SET @q = CONCAT('SELECT ''FROM hidden.t'', ', 'lib.f(n) FROM ',CONCAT(@DB,'.', @tbl),' WHERE id=?');
        PREPARE stmt FROM @Q; EXECUTE stmt USING @id; DEALLOCATE PREPARE stmt;
        PREPARE stmt FROM 'CALL lib.p(?)';
        PREPARE stmt FROM 'INSERT INTO log_tbl(n) SELECT n FROM input_t';
        END"#;
        let refs = scan(
            body,
            "app",
            "NO_BACKSLASH_ESCAPES,ANSI_QUOTES",
            &BTreeSet::new(),
        )?;
        assert_eq!(
            refs.prepared,
            Prepared {
                fixed: 3,
                unresolved: 0
            }
        );
        assert_eq!(
            refs.relations,
            BTreeSet::from([
                ("Mixed".into(), "source".into()),
                ("app".into(), "log_tbl".into()),
                ("app".into(), "input_t".into())
            ])
        );
        assert_eq!(
            refs.routines,
            BTreeSet::from([
                Key {
                    kind: Kind::Function,
                    database: "lib".into(),
                    name: "f".into()
                },
                Key {
                    kind: Kind::Procedure,
                    database: "lib".into(),
                    name: "p".into()
                }
            ])
        );
        Ok(())
    }

    #[test]
    fn execution_boundaries_do_not_leak_known_values() -> Result<()> {
        for boundary in [
            "CALL reset_it()",
            "IF x THEN SET @q=other; END IF",
            "SELECT 1 INTO @q",
            "SET @q=CONCAT(supplied,' FROM hidden.t')",
            "SET @q=RAND()",
            "/*!80000 SET @q = @other */",
        ] {
            let body = format!(
                "BEGIN SET @q='SELECT * FROM stale.t';{boundary};PREPARE s FROM @q;EXECUTE s; END"
            );
            let refs = scan(&body, "app", "", &BTreeSet::new())?;
            assert_eq!(
                refs.prepared,
                Prepared {
                    fixed: 0,
                    unresolved: 1
                },
                "{boundary}"
            );
            assert!(refs.relations.is_empty(), "{boundary}");
        }
        Ok(())
    }

    #[test]
    fn prepared_strings_preserve_escapes_and_ignore_non_queries() -> Result<()> {
        let refs = scan(
            r#"BEGIN
          CREATE TEMPORARY TABLE scratch(x INT);
          PREPARE a FROM 'SELECT \'FROM bad.t\', a FROM ' 'lib.people JOIN scratch ON 1';
          PREPARE b FROM "SELECT 'JOIN fake.tbl' FROM lib.addresses";
          SET @other = 'DELETE FROM untouched.t';
          END"#,
            "app",
            "",
            &BTreeSet::new(),
        )?;
        assert_eq!(
            refs.relations,
            BTreeSet::from([
                ("lib".into(), "people".into()),
                ("lib".into(), "addresses".into())
            ])
        );
        assert_eq!(
            refs.prepared,
            Prepared {
                fixed: 2,
                unresolved: 0
            }
        );
        Ok(())
    }

    #[test]
    fn excessive_constant_expansion_remains_unresolved() -> Result<()> {
        let nested = format!(
            "SET @q={} 'SELECT * FROM bad.t' {}; PREPARE s FROM @q",
            "CONCAT(".repeat(200),
            ")".repeat(200)
        );
        let doubled = format!(
            "SET @q='x';{} PREPARE s FROM @q",
            "SET @q=CONCAT(@q,@q);".repeat(25)
        );
        for body in [nested, doubled] {
            let refs = scan(&body, "app", "", &BTreeSet::new())?;
            assert_eq!(
                refs.prepared,
                Prepared {
                    fixed: 0,
                    unresolved: 1
                }
            );
            assert!(refs.relations.is_empty());
        }
        Ok(())
    }

    #[test]
    fn ctes_temporary_tables_and_prepared_sql() -> Result<()> {
        let body = r#"BEGIN CREATE TEMPORARY TABLE t(i INT); INSERT INTO t VALUES(2);
        WITH x AS (SELECT * FROM "d"."source"), y AS (SELECT * FROM x) SELECT * FROM y JOIN t ON 1;
        PREPARE s FROM @query; EXECUTE s; END"#;
        let refs = scan(body, "app", "ANSI_QUOTES", &BTreeSet::new())?;
        assert_eq!(
            refs.relations,
            BTreeSet::from([("d".into(), "source".into())])
        );
        assert!(refs.runtime_sql);
        Ok(())
    }
}
