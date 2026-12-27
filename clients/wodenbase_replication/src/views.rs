//! Inspect stored object bindings through metadata, without running user SQL.
mod programs;
use super::*;
pub use programs::Program;
use schema::Object;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use storage::Manifest;

#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum Kind {
    Table,
    View,
    Function,
    Procedure,
    Trigger,
    Event,
}
impl Kind {
    fn sql(self) -> &'static str {
        match self {
            Self::Table => "TABLE",
            Self::View => "VIEW",
            Self::Function => "FUNCTION",
            Self::Procedure => "PROCEDURE",
            Self::Trigger => "TRIGGER",
            Self::Event => "EVENT",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Key {
    database: String,
    name: String,
    kind: Kind,
}

#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord, Deserialize, Serialize)]
struct Dependency {
    #[serde(flatten)]
    key: Key,
    signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folded_signature: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    columns: Vec<String>,
    security: String,
    check_option: String,
    updatable: bool,
    dependencies: Vec<Dependency>,
}

pub type Views = BTreeMap<String, View>;

fn digest(value: &impl Serialize) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(value)?)
        .to_hex()
        .to_string())
}

fn program_signature(
    key: &Key,
    sql: &str,
    settings: &creation::Creation,
    mode: Option<&str>,
    target: names::Target,
) -> Result<String> {
    let modes = mode.unwrap_or_default().split(',').collect::<BTreeSet<_>>();
    let escapes = !modes.contains("NO_BACKSLASH_ESCAPES");
    let body = if target.folds() {
        definition::target_signature(
            sql,
            &key.database.to_ascii_lowercase(),
            key.kind.sql(),
            escapes,
            target,
        )?
    } else {
        definition::object_signature(sql, &key.database, key.kind.sql(), escapes)?
    };
    digest(&(settings, modes, body))
}

fn table_signature(
    columns: &[schema::Column],
    generated: &[schema::Generated],
    ddl: &str,
    info: &collation::Collations,
) -> Result<String> {
    // The contents, AUTO_INCREMENT high-water mark and physical indexes
    // of a table outside the dump are not properties of the view.
    let tokens = definition::tokens(ddl, true)?;
    let settings = info.text_collations(&tokens)?;
    let declarations = definition::declaration_signature(&tokens, false)?;
    digest(&(columns, generated, settings, declarations))
}

// MySQL may omit cross-database stored functions from VIEW_ROUTINE_USAGE.
// Only inspect qualified calls after AS. A view's explicit column list
// and SQL-looking text in a quoted literal are not calls.
fn qualified_functions(ddl: &str) -> Result<BTreeSet<Key>> {
    let tokens = definition::tokens(ddl, true)?;
    let start = tokens
        .iter()
        .position(|s| s.eq_ignore_ascii_case("AS"))
        .context("missing view query")?;
    let mut functions = BTreeSet::new();
    for w in tokens[start + 1..].windows(4) {
        if w[1] == "." && w[3] == "(" {
            functions.insert(Key {
                database: definition::identifier(w[0])?,
                name: definition::identifier(w[2])?.to_ascii_lowercase(),
                kind: Kind::Function,
            });
        }
    }
    Ok(functions)
}

fn links(c: &mut Conn, key: &Key, ddl: &str) -> Result<BTreeSet<Key>> {
    let mut keys = qualified_functions(ddl)?;
    let db = lit(&key.database);
    let name = lit(&key.name);
    let functions: Vec<(String, String)> = c.query(format!(
        "SELECT SPECIFIC_SCHEMA,SPECIFIC_NAME FROM information_schema.view_routine_usage
         WHERE TABLE_SCHEMA={db} AND TABLE_NAME={name}"
    ))?;
    for (database, function) in functions {
        keys.insert(Key {
            database,
            name: function.to_ascii_lowercase(),
            kind: Kind::Function,
        });
    }
    let tables: Vec<(String, String)> = c.query(format!(
        "SELECT TABLE_SCHEMA,TABLE_NAME FROM information_schema.view_table_usage
         WHERE VIEW_SCHEMA={db} AND VIEW_NAME={name}"
    ))?;
    for (database, name) in tables {
        keys.insert(relation(c, database, name)?);
    }
    Ok(keys)
}

fn relation(c: &mut Conn, database: String, name: String) -> Result<Key> {
    // INFORMATION_SCHEMA is owned by the server. Its system views are
    // external relations, not user views to traverse or recreate.
    if database.eq_ignore_ascii_case("information_schema") {
        return Ok(Key {
            database: "information_schema".into(),
            name: name.to_ascii_lowercase(),
            kind: Kind::Table,
        });
    }
    let ty: Option<String> = c.query_first(format!(
        "SELECT TABLE_TYPE FROM information_schema.tables WHERE TABLE_SCHEMA={} AND TABLE_NAME={}",
        lit(&database),
        lit(&name)
    ))?;
    let kind = match ty.as_deref() {
        Some("VIEW") => Kind::View,
        Some("BASE TABLE") => Kind::Table,
        _ => bail!("missing or unsupported relation {database}.{name}"),
    };
    Ok(Key {
        database,
        name,
        kind,
    })
}

struct Node {
    signature: String,
    folded_signature: Option<String>,
    view: Option<View>,
    links: BTreeSet<Key>,
    runtime_sql: bool,
    prepared: programs::Prepared,
}

fn inspect(
    c: &mut Conn,
    key: &Key,
    info: &collation::Collations,
    catalog: &mut programs::Catalog,
) -> Result<Node> {
    let db = &key.database;
    let name = &key.name;
    if key.kind == Kind::Table && db.eq_ignore_ascii_case("information_schema") {
        // MySQL exposes uppercase catalog names even on case-sensitive
        // hosts. Compare the ordered public projection, not the server's
        // internal SQL or inferred nullability of its metadata expressions.
        let filter = format!(
            "LOWER(TABLE_SCHEMA)='information_schema' AND LOWER(TABLE_NAME)={}",
            lit(&name.to_ascii_lowercase())
        );
        let ty: Option<String> = c.query_first(format!(
            "SELECT TABLE_TYPE FROM information_schema.tables WHERE {filter}"
        ))?;
        ensure!(
            ty.as_deref() == Some("SYSTEM VIEW"),
            "missing or unsupported system view {db}.{name}"
        );
        let columns: Vec<(String, String)> = c.query(format!(
            "SELECT COLUMN_NAME,COLUMN_TYPE FROM information_schema.columns WHERE {filter} ORDER BY ORDINAL_POSITION"
        ))?;
        ensure!(
            !columns.is_empty(),
            "system view columns unavailable: {db}.{name}"
        );
        return Ok(Node {
            signature: digest(&("SYSTEM VIEW", columns))?,
            folded_signature: None,
            view: None,
            links: BTreeSet::new(),
            runtime_sql: false,
            prepared: Default::default(),
        });
    }
    // Select the defining schema so SHOW CREATE does not qualify the
    // object's own name differently depending on the previous statement.
    c.query_drop(format!("USE {}", ident(db)))?;
    let row = schema::show(c, key.kind.sql(), name)?;
    let routine = matches!(key.kind, Kind::Function | Kind::Procedure);
    let pos = match key.kind {
        Kind::View | Kind::Table => 1,
        Kind::Event => 3,
        _ => 2,
    };
    let ddl = row
        .get::<Option<String>, _>(pos)
        .flatten()
        .context("definition is not visible")?;
    if matches!(key.kind, Kind::Trigger | Kind::Event) {
        // Trigger and event definitions are verified separately. Neither
        // is a callable dependency of another stored program.
        let mode: String = row.get(1).context("missing stored SQL mode")?;
        let (links, runtime_sql, prepared) = catalog.read(c, key, &mode, &ddl)?;
        return Ok(Node {
            signature: String::new(),
            folded_signature: None,
            view: None,
            links,
            runtime_sql,
            prepared,
        });
    }
    let mut folded_signature = None;
    let signature = if key.kind == Kind::Table {
        let columns = schema::columns(c, db, name)?;
        table_signature(&columns.writable, &columns.generated, &ddl, info)?
    } else {
        let settings = creation::Creation::read(&row, key.kind.sql())?;
        let mode = if routine {
            row.get::<String, _>(1)
        } else {
            None
        };
        let signature =
            program_signature(key, &ddl, &settings, mode.as_deref(), names::Target::Exact)?;
        if key.kind == Kind::View {
            let folded = program_signature(key, &ddl, &settings, None, names::Target::Lower)?;
            if folded != signature {
                folded_signature = Some(folded);
            }
        }
        signature
    };
    let mut node = Node {
        signature,
        folded_signature,
        view: None,
        links: BTreeSet::new(),
        runtime_sql: false,
        prepared: Default::default(),
    };
    if routine {
        let mode: String = row.get(1).context("missing routine mode")?;
        (node.links, node.runtime_sql, node.prepared) = catalog.read(c, key, &mode, &ddl)?;
    }
    if key.kind == Kind::View {
        let filter = format!("TABLE_SCHEMA={} AND TABLE_NAME={}", lit(db), lit(name));
        let (security,check_option,updatable):(String,String,String)=c.query_first(format!(
            "SELECT SECURITY_TYPE,CHECK_OPTION,IS_UPDATABLE FROM information_schema.views WHERE {filter}"
        ))?.context("missing view metadata")?;
        let columns:Vec<String>=c.query(format!(
            "SELECT COLUMN_NAME FROM information_schema.columns WHERE {filter} ORDER BY ORDINAL_POSITION"
        ))?;
        ensure!(
            !columns.is_empty(),
            "view output columns unavailable: {db}.{name}"
        );
        node.links = links(c, key, &ddl)?;
        node.view = Some(View {
            columns,
            security,
            check_option,
            updatable: updatable == "YES",
            dependencies: vec![],
        });
    }
    Ok(node)
}

pub fn capture(c: &mut Conn, db: &str, objects: &[Object]) -> Result<(Views, Vec<Program>)> {
    let mut views = Views::new();
    let mut programs = vec![];
    if !objects.iter().any(|o| o.kind != sequence::KIND) {
        return Ok((views, programs));
    }
    let info = collation::Collations::defaults(c)?;
    let mut catalog = programs::Catalog::default();
    let mut cache = BTreeMap::new();
    for o in objects.iter().filter(|o| o.kind != sequence::KIND) {
        let kind = if o.kind == "VIEW" {
            Kind::View
        } else {
            programs::kind(&o.kind).context("invalid stored object type")?
        };
        let name = if matches!(kind, Kind::Function | Kind::Procedure) {
            o.name.to_ascii_lowercase()
        } else {
            o.name.clone()
        };
        let root = Key {
            database: db.to_owned(),
            name,
            kind,
        };
        let mut seen = BTreeSet::new();
        let mut todo = vec![root.clone()];
        let mut runtime_sql = false;
        let mut prepared = programs::Prepared::default();
        while let Some(key) = todo.pop() {
            if !seen.insert(key.clone()) {
                continue;
            }
            if !cache.contains_key(&key) {
                let node = inspect(c, &key, &info, &mut catalog).with_context(|| {
                    format!(
                        "reading dependency {} {}.{} for {} {db}.{}",
                        key.kind.sql(),
                        key.database,
                        key.name,
                        o.kind,
                        o.name
                    )
                })?;
                cache.insert(key.clone(), node);
            }
            let node = &cache[&key];
            runtime_sql |= node.runtime_sql;
            prepared.fixed += node.prepared.fixed;
            prepared.unresolved += node.prepared.unresolved;
            for child in &node.links {
                // Recursion is legal in stored procedures. Follow each
                // dependency once and exclude the root from its own closure.
                ensure!(
                    kind != Kind::View || key.kind != Kind::View || child != &root,
                    "cyclic dependency on view {db}.{}",
                    o.name
                );
                todo.push(child.clone());
            }
        }
        if runtime_sql {
            eprintln!("warning: {} {db}.{} has runtime-dependent SQL; fixed PREPARE texts: {}, unresolved: {}; review dynamic dependencies separately",o.kind,o.name,prepared.fixed,prepared.unresolved);
        }
        seen.remove(&root);
        let dependencies = seen
            .into_iter()
            .map(|key| Dependency {
                signature: cache[&key].signature.clone(),
                folded_signature: cache[&key].folded_signature.clone(),
                key,
            })
            .collect();
        if kind == Kind::View {
            let mut view = cache[&root].view.clone().context("missing root view")?;
            view.dependencies = dependencies;
            views.insert(o.name.clone(), view);
        } else {
            programs.push(Program {
                kind,
                name: o.name.clone(),
                dependencies,
                runtime_sql,
                prepared: runtime_sql.then_some(prepared),
            });
        }
    }
    c.query_drop(format!("USE {}", ident(db)))?;
    Ok((views, programs))
}

pub fn program_checksum(programs: &[Program]) -> Result<Option<String>> {
    if programs.is_empty() {
        return Ok(None);
    }
    Ok(Some(digest(&programs)?))
}

pub fn checksum(views: &Views) -> Result<Option<String>> {
    if views.is_empty() {
        return Ok(None);
    }
    Ok(Some(digest(views)?))
}

pub fn validate(m: &Manifest) -> Result<()> {
    let views = m
        .objects
        .iter()
        .filter(|o| o.kind == "VIEW")
        .map(|o| &o.name)
        .collect::<BTreeSet<_>>();
    ensure!(
        views.len() == m.views.len() && m.views.keys().all(|name| views.contains(name)),
        "missing or unexpected view metadata; re-export from the original database"
    );
    ensure!(
        checksum(&m.views)? == m.view_checksum,
        "view metadata checksum mismatch: {}",
        m.database
    );
    let expected = m
        .objects
        .iter()
        .filter_map(|o| programs::kind(&o.kind).map(|kind| (kind, &o.name)))
        .collect::<Vec<_>>();
    ensure!(
        m.programs.iter().map(|p| (p.kind, &p.name)).eq(expected),
        "missing or unexpected stored program metadata; re-export from the original database"
    );
    ensure!(
        program_checksum(&m.programs)? == m.program_checksum,
        "stored program metadata checksum mismatch: {}",
        m.database
    );
    for p in &m.programs {
        ensure!(p.runtime_sql==p.prepared.is_some(),"missing or inconsistent prepared SQL metadata for {}.{}; re-export from the original database",m.database,p.name);
    }
    for (name, v) in &m.views {
        ensure!(
            !v.columns.is_empty()
                && matches!(v.security.as_str(), "DEFINER" | "INVOKER")
                && matches!(v.check_option.as_str(), "NONE" | "LOCAL" | "CASCADED"),
            "invalid view metadata: {name}"
        );
    }
    for (name, deps) in m
        .views
        .iter()
        .map(|(name, v)| (name, &v.dependencies))
        .chain(m.programs.iter().map(|p| (&p.name, &p.dependencies)))
    {
        ensure!(
            deps.windows(2).all(|w| w[0].key < w[1].key),
            "unordered or duplicate dependencies: {name}"
        );
        for dep in deps {
            ensure!(
                !dep.key.name.is_empty()
                    && !dep.key.database.is_empty()
                    && blake3::Hash::from_hex(&dep.signature).is_ok()
                    && dep.folded_signature.as_ref().is_none_or(
                        |v| dep.key.kind == Kind::View && blake3::Hash::from_hex(v).is_ok()
                    ),
                "invalid stored object dependency: {name}"
            );
        }
    }
    Ok(())
}

pub fn references(m: &Manifest) -> impl Iterator<Item = (&str, Option<&str>)> {
    m.views
        .values()
        .flat_map(|v| &v.dependencies)
        .chain(m.programs.iter().flat_map(|p| &p.dependencies))
        .map(|d| {
            let name =
                matches!(d.key.kind, Kind::View | Kind::Table).then_some(d.key.name.as_str());
            (d.key.database.as_str(), name)
        })
}

fn planned(key: &Key, cfg: &Config, m: &Manifest, info: &collation::Collations) -> Result<String> {
    if key.kind == Kind::Table {
        let table = m
            .tables
            .iter()
            .find(|t| t.name == key.name)
            .context("referenced table absent from dump")?;
        return table_signature(
            &table.columns,
            &table.generated,
            &table.ddl.statement(&cfg.dir)?,
            info,
        );
    }
    let obj = m
        .objects
        .iter()
        .find(|o| {
            o.kind == key.kind.sql()
                && if matches!(key.kind, Kind::Function | Kind::Procedure) {
                    o.name.eq_ignore_ascii_case(&key.name)
                } else {
                    o.name == key.name
                }
        })
        .context("referenced program or view absent from dump")?;
    program_signature(
        key,
        &obj.ddl.statement(&cfg.dir)?,
        obj.creation.as_ref().context("missing creation context")?,
        obj.sql_mode.as_deref(),
        m.target,
    )
}

pub fn preflight(c: &mut Conn, configs: &[Config], group: &[Manifest]) -> Result<()> {
    if group
        .iter()
        .all(|m| m.views.is_empty() && m.programs.is_empty())
    {
        return Ok(());
    }
    let info = collation::Collations::defaults(c)?;
    let mut catalog = programs::Catalog::default();
    let mut signatures = BTreeMap::new();
    for m in group {
        for p in m.programs.iter().filter(|p| p.runtime_sql) {
            let counts = p.prepared.context("missing prepared SQL metadata")?;
            eprintln!("warning: {} {}.{} has runtime-dependent SQL; fixed PREPARE texts: {}, unresolved: {}; check dynamic dependencies before cutover",p.kind.sql(),m.database,p.name,counts.fixed,counts.unresolved);
        }
        let objects = m
            .views
            .iter()
            .map(|(name, v)| ("view", name, &v.dependencies))
            .chain(
                m.programs
                    .iter()
                    .map(|p| (p.kind.sql(), &p.name, &p.dependencies)),
            );
        for (kind, name, deps) in objects {
            for dep in deps {
                let key = &dep.key;
                if !signatures.contains_key(key) {
                    let selected = configs
                        .iter()
                        .zip(group)
                        .find(|(_, m)| m.database == key.database);
                    let retained_table = if let Some((cfg, _)) = selected {
                        key.kind == Kind::Table
                            && cfg.existing == config::Existing::Skip
                            && c.query_first::<u8, _>(format!(
                                "SELECT 1 FROM information_schema.tables WHERE TABLE_SCHEMA={}
                                 AND TABLE_NAME={} AND TABLE_TYPE='BASE TABLE'",
                                lit(&key.database),
                                lit(&key.name)
                            ))?
                            .is_some()
                    } else {
                        false
                    };
                    let signature = match selected.filter(|_| !retained_table) {
                        Some((cfg, member)) => planned(key, cfg, member, &info),
                        None => inspect(c, key, &info, &mut catalog).map(|node| node.signature),
                    }
                    .with_context(|| {
                        format!(
                            "missing or inaccessible {kind} dependency {} {}.{} for {}.{name}",
                            key.kind.sql(),
                            key.database,
                            key.name,
                            m.database
                        )
                    })?;
                    signatures.insert(key, signature);
                }
                ensure!(
                    signatures[key] == dep.signature,
                    "{kind} dependency mismatch: {}.{} needs {} {}.{}",
                    m.database,
                    name,
                    key.kind.sql(),
                    key.database,
                    key.name
                );
            }
        }
    }
    Ok(())
}

// Only called after checksumming the source metadata. Preserve the exact
// signature for case-sensitive targets and bind a separate view signature
// where the destination stores relation identifiers in lowercase.
pub fn bind(views: &mut Views, programs: &mut [Program], target: names::Target) -> Result<()> {
    if !target.folds() {
        return Ok(());
    }
    for (mut name, view) in std::mem::take(views) {
        target.relation(&mut name);
        ensure!(views.insert(name, view).is_none(), "duplicate target view");
    }
    for p in programs.iter_mut() {
        target.object(p.kind.sql(), &mut p.name);
    }
    for deps in views
        .values_mut()
        .map(|v| &mut v.dependencies)
        .chain(programs.iter_mut().map(|p| &mut p.dependencies))
    {
        for d in deps.iter_mut() {
            target.relation(&mut d.key.database);
            if matches!(d.key.kind, Kind::View | Kind::Table) {
                target.relation(&mut d.key.name);
            }
            if let Some(s) = d.folded_signature.take() {
                d.signature = s;
            }
        }
        deps.sort_by(|a, b| a.key.cmp(&b.key));
        ensure!(
            deps.windows(2)
                .all(|w| w[0].key != w[1].key || w[0].signature == w[1].signature),
            "conflicting dependencies on folded target"
        );
        deps.dedup();
    }
    Ok(())
}

pub fn verify(c: &mut Conn, m: &Manifest) -> Result<()> {
    let (mut actual, mut programs) = capture(c, &m.database, &m.objects)?;
    bind(&mut actual, &mut programs, m.target)?;
    for (expected, found) in m.programs.iter().zip(&programs) {
        ensure!(
            expected == found,
            "stored program dependency mismatch: {} {}.{}",
            expected.kind.sql(),
            m.database,
            expected.name
        );
    }
    for (name, expected) in &m.views {
        let found = actual.get(name).context("missing target view metadata")?;
        ensure!(
            found.columns == expected.columns,
            "view output column mismatch: {}.{name} expected {:?}, found {:?}",
            m.database,
            expected.columns,
            found.columns
        );
        ensure!(
            found.security == expected.security && found.check_option == expected.check_option,
            "view security or CHECK OPTION mismatch: {}.{name}",
            m.database
        );
        ensure!(
            found.dependencies == expected.dependencies,
            "view dependency mismatch: {}.{name}",
            m.database
        );
        ensure!(
            found.updatable == expected.updatable,
            "view IS_UPDATABLE mismatch: {}.{name}: source={}, target={}",
            m.database,
            expected.updatable,
            found.updatable
        );
    }
    Ok(())
}

#[test]
fn qualified_calls_exclude_aliases_and_strings() -> Result<()> {
    let sql = "CREATE VIEW `app`.`v` (`label`) AS SELECT `Ref`.`F`(t.a), 'bogus.call(1)' FROM `t`";
    let keys = qualified_functions(sql)?;
    assert_eq!(keys.len(), 1);
    assert_eq!(keys.first().unwrap().database, "Ref");
    assert_eq!(keys.first().unwrap().name, "f");
    Ok(())
}
