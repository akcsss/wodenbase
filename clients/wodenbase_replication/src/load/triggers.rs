//! Check trigger ownership and execution order before changing any database.
use super::*;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Group {
    table: String,
    timing: String,
    event: String,
}

type Chains = BTreeMap<Group, Vec<String>>;
pub(super) type Statements = HashMap<String, String>;

pub(super) type Aliases = HashMap<String, String>;

// SHOW CREATE resolves names with the server's actual trigger namespace.
// INFORMATION_SCHEMA filters alone can be accent-insensitive even when
// two differently accented triggers coexist on Wodenbase.
pub(super) fn resolve(
    c: &mut Conn,
    m: &Manifest,
    inventory: &mut [(String, String, String)],
) -> Result<Aliases> {
    let mut aliases = Aliases::new();
    {
        let present: HashSet<_> = inventory
            .iter()
            .filter(|(k, _, _)| k == "TRIGGER")
            .map(|(_, n, _)| n)
            .collect();
        if present.is_empty() {
            return Ok(aliases);
        }
        for o in m
            .objects
            .iter()
            .filter(|o| o.kind == "TRIGGER" && !present.contains(&o.name))
        {
            let row = match schema::show(c, "TRIGGER", &o.name) {
                Ok(row) => row,
                Err(e) if matches!(e.downcast_ref::<mysql::Error>(),Some(mysql::Error::MySqlError(err)) if err.code==1360) => {
                    continue
                }
                Err(e) => return Err(e),
            };
            let actual: String = row.get(0).context("missing resolved trigger name")?;
            ensure!(
                present.contains(&actual) && actual.eq_ignore_ascii_case(&o.name),
                "ambiguous trigger name on target: {} resolves to {actual}",
                o.name
            );
            ensure!(
                aliases.insert(actual, o.name.clone()).is_none(),
                "duplicate trigger binding: {}",
                o.name
            );
        }
    }
    for (kind, name, _) in inventory {
        if kind == "TRIGGER" {
            if let Some(original) = aliases.get(name) {
                name.clone_from(original);
            }
        }
    }
    Ok(aliases)
}

pub(super) fn check_names(c: &mut Conn, m: &Manifest, is_wb: bool) -> Result<()> {
    let names: Vec<_> = m
        .objects
        .iter()
        .filter(|o| o.kind == "TRIGGER")
        .map(|o| o.name.as_str())
        .collect();
    if names.len() < 2 {
        return Ok(());
    }
    let mut seen = HashSet::new();
    for name in &names {
        ensure!(
            seen.insert(name.to_ascii_lowercase()),
            "trigger names collide on target: {}.{name}",
            m.database
        );
    }
    if !is_wb && names.iter().any(|n| !n.is_ascii()) {
        // MySQL 8 uses utf8mb3_general_ci for trigger names, independent
        // of lower_case_table_names and the application's default collation.
        let list = lit(&serde_json::to_string(&names)?);
        let collision: Option<String> = c.query_first(format!(
            "SELECT MIN(n) FROM JSON_TABLE({list}, '$[*]' COLUMNS
             (n VARCHAR(64) CHARACTER SET utf8mb3 COLLATE utf8mb3_general_ci PATH '$'))
             AS names_in_dump GROUP BY n HAVING COUNT(*)>1 LIMIT 1"
        ))?;
        if let Some(name) = collision {
            bail!("trigger names collide on target: {}.{name}", m.database);
        }
    }
    Ok(())
}

// SHOW CREATE omits the original PRECEDES/FOLLOWS. The dump inventory is
// ordered by ACTION_ORDER, which is meaningful only within one group.
fn header(db: &str, name: &str, sql: &str, escapes: bool) -> Result<(Group, usize)> {
    let tokens = definition::tokens(sql, escapes)?;
    let start = tokens
        .iter()
        .position(|s| s.eq_ignore_ascii_case("TRIGGER"))
        .context("missing TRIGGER header")?;
    let mut t = &tokens[start + 1..];
    fn local(db: &str, t: &mut &[&str]) -> Result<String> {
        if t.get(1) == Some(&".") {
            ensure!(
                definition::identifier(t[0])? == db,
                "unexpected trigger schema"
            );
            *t = &t[2..];
        }
        let (token, rest) = t.split_first().context("missing trigger identifier")?;
        *t = rest;
        definition::identifier(token)
    }
    ensure!(local(db, &mut t)? == name, "unexpected trigger name");
    let [timing, event, on, rest @ ..] = t else {
        bail!("incomplete trigger header")
    };
    let timing = timing.to_ascii_uppercase();
    let event = event.to_ascii_uppercase();
    ensure!(
        matches!(timing.as_str(), "BEFORE" | "AFTER")
            && matches!(event.as_str(), "INSERT" | "UPDATE" | "DELETE")
            && on.eq_ignore_ascii_case("ON"),
        "invalid trigger timing or event"
    );
    t = rest;
    let table = local(db, &mut t)?;
    let [for_kw, each, row, body, ..] = t else {
        bail!("missing trigger body")
    };
    ensure!(
        for_kw.eq_ignore_ascii_case("FOR")
            && each.eq_ignore_ascii_case("EACH")
            && row.eq_ignore_ascii_case("ROW"),
        "missing FOR EACH ROW"
    );
    ensure!(
        !body.eq_ignore_ascii_case("PRECEDES") && !body.eq_ignore_ascii_case("FOLLOWS"),
        "unexpected trigger ordering clause in SHOW CREATE"
    );
    let offset = row.as_ptr() as usize - sql.as_ptr() as usize + row.len();
    Ok((
        Group {
            table,
            timing,
            event,
        },
        offset,
    ))
}

fn source(m: &Manifest, cfg: &Config) -> Result<Chains> {
    let mut chains = Chains::new();
    let mut names = HashSet::new();
    let tables: HashSet<_> = m.tables.iter().map(|t| &t.name).collect();
    for o in m.objects.iter().filter(|o| o.kind == "TRIGGER") {
        let sql = o.ddl.statement(&cfg.dir)?;
        let (mut group, _) = header(
            m.source_database.as_ref().unwrap_or(&m.database),
            &o.name,
            &sql,
            escapes(o),
        )
        .with_context(|| format!("reading trigger {}.{}", m.database, o.name))?;
        m.target.relation(&mut group.table);
        ensure!(
            names.insert(&o.name) && tables.contains(&group.table),
            "duplicate trigger or missing owner: {}",
            o.name
        );
        chains.entry(group).or_default().push(o.name.clone());
    }
    Ok(chains)
}

fn escapes(o: &Object) -> bool {
    !o.sql_mode
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .any(|s| s == "NO_BACKSLASH_ESCAPES")
}

fn target(c: &mut Conn, m: &Manifest, aliases: &Aliases) -> Result<Chains> {
    let mut result = Chains::new();
    let selected: HashSet<_> = m.tables.iter().map(|t| &t.name).collect();
    let names: HashSet<_> = m
        .objects
        .iter()
        .filter(|o| o.kind == "TRIGGER")
        .map(|o| &o.name)
        .collect();
    let rows: Vec<(String, String, String, String)> = c.query(format!(
        "SELECT TRIGGER_NAME,EVENT_OBJECT_TABLE,ACTION_TIMING,EVENT_MANIPULATION
         FROM information_schema.triggers WHERE TRIGGER_SCHEMA={} ORDER BY ACTION_ORDER",
        lit(&m.database)
    ))?;
    for (name, table, timing, event) in rows {
        let name = aliases.get(&name).cloned().unwrap_or(name);
        if selected.contains(&table) {
            result
                .entry(Group {
                    table,
                    timing,
                    event,
                })
                .or_default()
                .push(name);
        } else {
            ensure!(
                !names.contains(&name),
                "trigger {}.{name} belongs to unrelated table {table}",
                m.database
            );
        }
    }
    Ok(result)
}

// Missing triggers are created in source order. Insert each one before the
// next retained action in its chain, or append if no retained action follows.
fn anchors<'a>(wanted: &'a [String], retained: &'a [String]) -> Result<Vec<(&'a str, &'a str)>> {
    let mut existing = retained.iter().peekable();
    let mut insert = Vec::new();
    for name in wanted {
        if let Some(&next) = existing.peek() {
            if name == next {
                existing.next();
            } else {
                insert.push((name.as_str(), next.as_str()));
            }
        }
    }
    ensure!(
        existing.next().is_none(),
        "retained trigger order mismatch: expected {wanted:?}, found {retained:?}"
    );
    Ok(insert)
}

pub(super) fn preflight(
    c: &mut Conn,
    m: &Manifest,
    cfg: &Config,
    exists: bool,
    aliases: &Aliases,
) -> Result<Statements> {
    let desired = source(m, cfg)?;
    let mut statements = Statements::new();
    if !exists {
        return Ok(statements);
    }
    let current = target(c, m, aliases)?;
    let objects: HashMap<_, _> = m
        .objects
        .iter()
        .filter(|o| o.kind == "TRIGGER")
        .map(|o| (o.name.as_str(), o))
        .collect();
    for (group, found) in current {
        let table = &group.table;
        ensure!(
            !matches!(cfg.existing, Existing::Truncate | Existing::Append),
            "existing triggers on {table}: {found:?}"
        );
        for name in &found {
            ensure!(
                objects.contains_key(name.as_str()),
                "unrelated trigger {name} on {}.{table}",
                m.database
            );
        }
        if cfg.existing != Existing::Skip {
            continue;
        }
        let wanted = desired
            .get(&group)
            .with_context(|| format!("unexpected trigger group {group:?}"))?;
        for (name, next) in anchors(wanted, &found)
            .with_context(|| format!("planning triggers on {}.{table}", m.database))?
        {
            let o = objects[name];
            let mut sql = o.ddl.statement(&cfg.dir)?;
            let (_, pos) = header(
                m.source_database.as_ref().unwrap_or(&m.database),
                name,
                &sql,
                escapes(o),
            )?;
            sql.insert_str(pos, &format!(" PRECEDES {}", ident(next)));
            o.creation
                .as_ref()
                .context("missing trigger context")?
                .encode(&sql)?;
            statements.insert(name.into(), sql);
        }
    }
    Ok(statements)
}

pub(super) fn verify(c: &mut Conn, m: &Manifest, cfg: &Config, aliases: &Aliases) -> Result<()> {
    let desired = source(m, cfg)?;
    let current = target(c, m, aliases)?;
    for group in desired.keys().chain(current.keys()) {
        let expected = desired.get(group);
        let actual = current.get(group);
        ensure!(expected == actual, "trigger order or membership mismatch on {}.{} {} {}: expected {expected:?}, found {actual:?}",m.database,group.table,group.timing,group.event);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_actions_must_be_a_subsequence() -> Result<()> {
        let all = ["a", "b", "c", "d", "e", "f"].map(String::from);
        let keep = ["c", "e"].map(String::from);
        assert_eq!(anchors(&all, &keep)?, [("a", "c"), ("b", "c"), ("d", "e")]);
        assert!(anchors(&all, &["e", "c"].map(String::from)).is_err());
        assert!(anchors(&all, &["x"].map(String::from)).is_err());
        assert!(anchors(&all, &all)?.is_empty());
        assert!(anchors(&all, &[])?.is_empty());
        Ok(())
    }

    #[test]
    fn precedence_is_inserted_only_in_the_header() -> Result<()> {
        let sql = "CREATE DEFINER='FOR EACH ROW'@'%' TRIGGER `mydb`.`a``b` BEFORE INSERT ON `mydb`.`FOR EACH ROW` FOR EACH ROW /* keep */ SET NEW.n='FOR EACH ROW'";
        let (g, pos) = header("mydb", "a`b", sql, true)?;
        assert_eq!(g.table, "FOR EACH ROW");
        assert_eq!(&sql[pos..], " /* keep */ SET NEW.n='FOR EACH ROW'");
        assert!(header("other", "a`b", sql, true).is_err());
        assert!(header("mydb", "wrong", sql, true).is_err());
        Ok(())
    }
}
