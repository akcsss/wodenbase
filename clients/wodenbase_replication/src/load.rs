pub(crate) mod digest;
mod generated;
mod graph;
mod triggers;
use super::*;
use config::{Existing, ForeignKeyChecks, Format};
use mysql::LocalInfileHandler;
use schema::{Object, Table};
use std::cmp::Reverse;
use std::{
    collections::{BTreeSet, HashSet},
    io,
};
use storage::{Artifact, Manifest, Part};

type Contents = (u64, u128);
fn scan(c: &mut Conn, db: &str, t: &Table) -> Result<Contents> {
    scan_where(c, db, t, "")
}

fn scan_where(c: &mut Conn, db: &str, t: &Table, predicate: &str) -> Result<Contents> {
    let mut contents = (0, 0u128);
    let mut decoder = data::Decoder::new(t);
    let mut result = c.query_iter(format!("{}{predicate}", t.select(db)))?;
    while let Some(row) = result.next_text_packet(|buf| decoder.consume(buf, t, None)) {
        contents.0 += 1;
        contents.1 = contents.1.wrapping_add(row??);
    }
    drop(result);
    ensure!(c.warnings() == 0, "warnings verifying {}", t.name);
    Ok(contents)
}

pub(crate) fn infile_sql(t: &Table, degree: Option<usize>, quoted: bool) -> String {
    let mut fields = vec![];
    let mut set = vec![];
    for (i, col) in t.columns.iter().enumerate() {
        let name = ident(&col.name);
        if col.hex_input() {
            fields.push(format!("@wr{i}"));
            set.push(format!("{name}=UNHEX(@wr{i})"));
        } else {
            fields.push(name)
        }
    }
    let suffix = if set.is_empty() {
        String::new()
    } else {
        format!(" SET {}", set.join(","))
    };
    // The writer marks every part containing enclosure-sensitive values,
    // including empty strings and literal "NULL". Only the merged stream
    // needs client-side unquoting. Other loads send the original bytes.
    let (hint, enclosure) = match degree {
        None if !quoted => (String::new(), ""),
        None => (String::new(), r#" ENCLOSED BY '"'"#),
        Some(n) => (format!("/*+ PARALLEL({n}) */ "), ""),
    };
    format!(
        r#"LOAD DATA {hint}LOCAL INFILE 'wr-part' INTO TABLE {} CHARACTER SET utf8mb4 FIELDS TERMINATED BY ','{enclosure} ESCAPED BY '\\' LINES TERMINATED BY '\n' ({}){suffix}"#,
        ident(&t.name),
        fields.join(",")
    )
}

fn infile(
    c: &mut Conn,
    t: &Table,
    root: &std::path::Path,
    files: Vec<(Artifact, bool)>,
    degree: Option<usize>,
    lanes: usize,
) -> Result<u64> {
    let sql = infile_sql(t, degree, files.iter().any(|(_, quoted)| *quoted));
    let mut files = Some(files);
    let root = root.to_path_buf();
    c.set_local_infile_handler(Some(LocalInfileHandler::new(move |requested, out| {
        if requested != b"wr-part" {
            return Err(io::Error::other("unexpected LOCAL file"));
        }
        let mut parts = files
            .take()
            .ok_or_else(|| io::Error::other("repeated LOCAL request"))?;
        if degree.is_none() {
            for (_, quoted) in &mut parts {
                *quoted = false;
            }
        }
        csv_pipe::upload(&root, &parts, lanes, |block| out.send_block(block))
    })));
    let result = checked(c, &sql);
    c.set_local_infile_handler(None);
    result
}

// DATE and DATETIME can contain non-calendar dates in both engines.
// Scope the extra mode to the table, including its defaults and probes.
// Workers are reused across tables and databases.
fn with_calendar<R>(c: &mut Conn, t: &Table, f: impl FnOnce(&mut Conn) -> Result<R>) -> Result<R> {
    if !t.has_calendar() {
        return f(c);
    }
    calendar_mode(c, f)
}

fn calendar_mode<R>(c: &mut Conn, f: impl FnOnce(&mut Conn) -> Result<R>) -> Result<R> {
    c.query_drop(
        "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES'",
    )?;
    // An interrupted LOCAL callback leaves the peer waiting for upload
    // packets. Never issue another query on this connection after failure.
    // All callers propagate errors and discard the failed worker.
    let value = f(c)?;
    c.query_drop(config::RESET_SQL_MODE)
        .context("resetting SQL mode after calendar table operation")?;
    Ok(value)
}

fn write(c: &mut Conn, cfg: &Config, m: &Manifest, p: &Part, local: bool) -> Result<()> {
    let t = &m.tables[p.table];

    c.query_drop(format!("USE {}", ident(&m.database)))?;
    with_calendar(c, t, |c| {
        c.query_drop("START TRANSACTION")?;
        let result = if local
            && !p.text_aliases
            && !t.columns.is_empty()
            && t.json_paths.is_empty()
            && !t.has_domains()
            && !t.columns.iter().any(|col| col.spatial() || col.vector())
        {
            infile(c, t, &cfg.dir, vec![(p.file.clone(), p.quoted)], None, 1)
        } else {
            data::insert_file(c, t, m.format, p.file.open(&cfg.dir)?)
        };
        match result {
            Ok(n) if n == p.rows => {
                c.query_drop("COMMIT")
                    .context("commit outcome unknown; do not replay without verification")?;
                eprintln!("committed {} ({n} rows)", p.file.path);
                Ok(())
            }
            other => {
                let err = match other {
                    Ok(n) => anyhow::anyhow!("expected {} rows, loaded {n}", p.rows),
                    Err(err) => err,
                };
                Err(rollback_after_error(
                    c,
                    err.context(format!("loading {}", p.file.path)),
                ))
            }
        }
    })
}

fn create_object(c: &mut Conn, cfg: &Config, o: &Object, positioned: Option<&str>) -> Result<()> {
    let original;
    let stmt = if let Some(sql) = positioned {
        sql
    } else {
        original = creation::statement(o, cfg)?;
        &original
    };
    creation::in_context(c, o, |c| {
        let ctx = o.creation.as_ref().context("missing creation context")?;
        let encoded = ctx.encode(stmt)?;
        c.query_drop_encoded(&encoded)
            .context("creating object in original client encoding")?;
        diagnostics(c, stmt)?;
        Ok(())
    })?;
    if o.enabled {
        eprintln!(
            "event {} restored DISABLED; enable after cutover with original DEFINER {}",
            o.name, o.definer
        )
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Pending<'a> {
    cfg: &'a Config,
    db: &'a str,
    object: &'a Object,
    positioned: Option<&'a str>,
    defaults: Option<&'a creation::DatabaseDefaults>,
}

fn restore_objects(c: &mut Conn, mut pending: Vec<Pending<'_>>) -> Result<()> {
    // Retry only unresolved dependencies between stored programs and views.
    while !pending.is_empty() {
        let mut retry = vec![];
        let mut failures = vec![];
        for item in pending.iter().copied() {
            let Pending {
                cfg,
                db,
                object: o,
                positioned,
                defaults,
            } = item;
            c.query_drop(format!("USE {}", ident(db)))?;
            let created = match defaults {
                Some(plan) => {
                    plan.create(c, cfg, o, |conn| create_object(conn, cfg, o, positioned))
                }
                None => create_object(c, cfg, o, positioned),
            };
            if let Err(e) = created {
                let dependency = matches!(
                    e.downcast_ref::<mysql::Error>(),
                    Some(mysql::Error::MySqlError(err)) if matches!(err.code, 1146 | 1305 | 1356)
                );
                if !dependency || matches!(o.kind.as_str(), "TRIGGER" | "EVENT") {
                    return Err(e.context(format!("creating {} {}", o.kind, o.name)));
                }
                failures.push(format!("{} {}: {e:#}", o.kind, o.name));
                retry.push(item);
            } else {
                eprintln!("created {} {}", o.kind, o.name)
            }
        }
        ensure!(
            retry.len() < pending.len(),
            "unresolved dependencies: {failures:?}"
        );
        pending = retry;
    }
    Ok(())
}

struct Preflight<'a> {
    existing_db: bool,
    tables: BTreeSet<String>,
    skip: HashSet<usize>,
    expected: Vec<Contents>,
    create: Vec<&'a Object>,
    drop_objects: Vec<&'a Object>,
    positioned: triggers::Statements,
}

fn preflight<'a>(
    c: &mut Conn,
    cfg: &Config,
    m: &'a Manifest,
    members: &foreign::Members<'_>,
) -> Result<Preflight<'a>> {
    let db = &m.database;
    let quoted = ident(db);
    let catalog_db = c.query_first::<String, _>(format!(
        "SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME={}",
        lit(db)
    ))?;
    let existing_db = catalog_db.is_some();
    let mut tables = BTreeSet::new();
    let mut objects = BTreeSet::new();
    let mut aliases = triggers::Aliases::new();
    if let Some(actual) = catalog_db {
        c.query_drop(format!("USE {quoted}"))?;
        tables.extend(schema::table_names(c, db)?);
        let mut inventory = schema::inventory(c, db, m.target)?;
        names::check_spelling(
            m,
            &actual,
            tables.iter().chain(
                inventory
                    .iter()
                    .filter(|(k, _, _)| k == "VIEW")
                    .map(|(_, n, _)| n),
            ),
        )?;
        aliases = triggers::resolve(c, m, &mut inventory)?;
        for (k, n, _) in inventory {
            objects.insert((k, n));
        }
    }
    let mut collations = None;
    if existing_db {
        let info = collation::Collations::read(c, db)?;
        info.database(c, db, &m.create_db.statement(&cfg.dir)?)?;
        collations = Some(info);
    }
    let existing_indexes =
        if existing_db && matches!(cfg.existing, Existing::Append | Existing::Truncate) {
            schema::indexes(c, db)?
        } else {
            Default::default()
        };
    let mut skip = HashSet::new();
    let mut expected = vec![(0u64, 0u128); m.tables.len()];
    let mut conflicts = vec![];
    for (i, t) in m.tables.iter().enumerate() {
        ensure!(
            !objects.contains(&("VIEW".into(), t.name.clone())),
            "{} is a view at target",
            t.name
        );
        if !tables.contains(&t.name) {
            continue;
        }
        match cfg.existing {
            Existing::Error => conflicts.push(t.name.clone()),
            Existing::Skip => {
                skip.insert(i);
                eprintln!("skipping {}", t.name)
            }
            Existing::Truncate | Existing::Append => {
                let cols = schema::columns(c, db, &t.name)?;
                ensure!(
                    cols.writable == t.columns,
                    "incompatible target columns: {}",
                    t.name
                );
                ensure!(
                    cols.generated == t.generated,
                    "generated column definition mismatch: {}",
                    t.name
                );
                ensure!(
                    t.indexes == existing_indexes.get(&t.name).cloned().unwrap_or_default(),
                    "incompatible indexes: {}",
                    t.name
                );
                let ddl = t.ddl.statement(&cfg.dir)?;
                collations
                    .as_ref()
                    .context("missing target metadata")?
                    .table(&t.name, &ddl)?;
                definition::verify_table(c, t, &ddl, false)?;
                if cfg.existing == Existing::Append {
                    expected[i] = scan(c, db, t)?;
                }
            }
            Existing::Drop => {}
        }
        if matches!(cfg.existing, Existing::Truncate | Existing::Drop) {
            let refs: Vec<(String, String)> = c.query(format!(
                "SELECT TABLE_SCHEMA,TABLE_NAME FROM information_schema.key_column_usage
                 WHERE REFERENCED_TABLE_SCHEMA={} AND REFERENCED_TABLE_NAME={}",
                lit(db),
                lit(&t.name)
            ))?;
            for (s, n) in refs {
                ensure!(
                    cfg.existing == Existing::Drop
                        && (members.contains_key(&(s.as_str(), n.as_str()))
                            || s == *db
                                && m.tables
                                    .iter()
                                    .any(|x| x.name == n && x.parents.contains(&t.name))),
                    "{} referenced by {s}.{n}",
                    t.name
                );
            }
        }
    }
    let mut create = vec![];
    let mut drop_objects = vec![];
    for o in &m.objects {
        ensure!(
            schema::KINDS.contains(&o.kind.as_str()) || o.kind == sequence::KIND,
            "invalid object type"
        );
        ensure!(
            o.kind != "VIEW" || !tables.contains(&o.name),
            "table conflicts with view {}",
            o.name
        );
        if objects.contains(&(o.kind.clone(), o.name.clone())) {
            match cfg.existing {
                Existing::Error => {
                    conflicts.push(o.name.clone());
                    continue;
                }
                Existing::Drop => drop_objects.push(o),
                _ => {
                    // These objects will survive the restore. A mismatch
                    // after TRUNCATE would be too late to protect the data.
                    if o.kind != sequence::KIND {
                        definition::verify_object(c, db, o, cfg, m.target).with_context(|| {
                            format!("checking retained {} {db}.{}", o.kind, o.name)
                        })?;
                    }
                    eprintln!("retaining existing {} {}", o.kind, o.name);
                    continue;
                }
            }
        }
        create.push(o);
    }
    ensure!(
        conflicts.is_empty(),
        "target conflicts (no changes made): {conflicts:?}"
    );
    let positioned = triggers::preflight(c, m, cfg, existing_db, &aliases)?;
    Ok(Preflight {
        positioned,
        existing_db,
        tables,
        skip,
        expected,
        create,
        drop_objects,
    })
}

// Equal-sized tables run in waves. Ten jobs with an eight-connection limit
// take two waves either way, so prefer 5+5 over 8+2. This also limits
// simultaneous server-side LOAD decoders and index sorts. For skewed sizes
// use the whole budget and schedule the largest tables first.
fn wave_limit(threads: usize, sizes: impl Iterator<Item = u64>) -> usize {
    let (count, min, max) = sizes.fold((0usize, u64::MAX, 0u64), |(n, lo, hi), size| {
        (n + 1, lo.min(size), hi.max(size))
    });
    if count == 0 || max > min.saturating_mul(2) {
        return threads;
    }
    count.div_ceil(count.div_ceil(threads))
}

type Constraints = Vec<(usize, String, Vec<String>)>;

struct Restore<'a> {
    cfg: &'a Config,
    m: &'a Manifest,
    pre: Preflight<'a>,
    defaults: Option<creation::DatabaseDefaults>,
    is_wb: bool,
    local: bool,
    levels: Vec<Vec<usize>>,
    external: HashSet<usize>,
    constraints: Constraints,
    detach: Vec<String>,
    sequences: Vec<sequence::Plan>,
    read_back: HashSet<usize>,
    indexes: Vec<(usize, String)>,
    needs: BTreeSet<String>,
}

fn prepare<'a>(
    c: &mut Conn,
    cfg: &'a Config,
    m: &'a Manifest,
    is_wb: bool,
    members: &foreign::Members<'_>,
) -> Result<Restore<'a>> {
    let db = &m.database;
    ensure!(
        is_wb
            || !m
                .tables
                .iter()
                .any(|t| t.read_columns().any(|col| col.vector())),
        "native VECTOR requires Wodenbase"
    );
    ensure!(
        is_wb || !m.objects.iter().any(|o| o.kind == sequence::KIND),
        "native SEQUENCE requires Wodenbase"
    );
    triggers::check_names(c, m, is_wb)?;
    let defaults = creation::preflight(c, cfg, m)?;
    let pre = preflight(c, cfg, m, members)?;
    let external = foreign::preflight(c, cfg, m, &pre.skip, &pre.tables, members)?;
    let local = m.format == Format::Csv
        && cfg.local
        && matches!(
            c.query_first::<String, _>("SELECT @@local_infile")?
                .as_deref(),
            Some("1" | "ON")
        );
    let replace = cfg.existing == Existing::Drop;
    let grouped = !members.is_empty();
    let new_table = |t: &Table| replace || !pre.tables.contains(&t.name);
    let topology = schema::levels(&m.tables, &pre.skip, &HashSet::new());
    let mut constraints = vec![];
    let mut needs = BTreeSet::new();
    let defer_local = topology.is_err() || (!pre.existing_db && local && is_wb && cfg.threads > 1);
    if grouped || defer_local {
        for (id, t) in m
            .tables
            .iter()
            .enumerate()
            .filter(|(id, _)| !pre.skip.contains(id))
        {
            if !grouped && t.parents.is_empty() {
                continue;
            }
            let ddl = t.ddl.statement(&cfg.dir)?;
            let keys = foreign::bound(m, &ddl)?;
            let cross = keys.values().filter(|key| {
                key.database != *db
                    && members.contains_key(&(key.database.as_str(), key.parent.as_str()))
            });
            if keys.is_empty() || !defer_local && cross.clone().next().is_none() {
                continue;
            }
            if !new_table(t) {
                needs.extend(cross.map(|key| key.database.clone()));
                continue;
            }
            let Some((base, parts)) = schema::separate_foreign_keys(&ddl) else {
                ensure!(
                    !grouped,
                    "cannot safely separate constraints for {db}.{}",
                    t.name
                );
                constraints.clear();
                break;
            };
            ensure!(
                parts.len() == keys.len(),
                "incomplete foreign key plan for {db}.{}",
                t.name
            );
            constraints.push((id, base, parts));
        }
    }
    let levels = if !constraints.is_empty() {
        ensure!(
            m.tables.iter().all(|t| t
                .parents
                .iter()
                .all(|p| m.tables.iter().any(|a| a.name == *p))),
            "missing FK dependency"
        );
        let deferred = constraints.iter().map(|(id, _, _)| *id).collect();
        schema::levels(&m.tables, &pre.skip, &deferred)?
    } else {
        topology?
    };
    let mut detach = vec![];
    if replace && pre.existing_db && (grouped || !constraints.is_empty()) {
        let selected: HashSet<_> = m.tables.iter().map(|t| &t.name).collect();
        for (child, keys) in foreign::inventory(c, db)? {
            if selected.contains(&child) {
                for (name, key) in keys {
                    if (key.database == *db && selected.contains(&key.parent))
                        || members.contains_key(&(key.database.as_str(), key.parent.as_str()))
                    {
                        detach.push(format!(
                            "ALTER TABLE {} DROP FOREIGN KEY {}",
                            ident(&child),
                            ident(&name)
                        ));
                    }
                }
            }
        }
    }
    let sequences = pre
        .create
        .iter()
        .filter(|o| o.kind == sequence::KIND)
        .map(|o| sequence::Plan::read(o, cfg))
        .collect::<Result<Vec<_>>>()?;
    Ok(Restore {
        cfg,
        m,
        pre,
        defaults,
        is_wb,
        local,
        levels,
        external,
        constraints,
        detach,
        sequences,
        read_back: HashSet::new(),
        indexes: vec![],
        needs,
    })
}

fn read_group(configs: &[Config]) -> Result<Vec<Manifest>> {
    let mut names = HashSet::new();
    let mut group = Vec::with_capacity(configs.len());
    for cfg in configs {
        let m = Manifest::read(cfg).with_context(|| format!("reading {}", cfg.dir.display()))?;
        ensure!(
            names.insert(m.database.clone()),
            "duplicate database in restore: {}",
            m.database
        );
        group.push(m);
    }
    Ok(group)
}

fn restore_order(plans: &[Restore<'_>]) -> Result<Vec<usize>> {
    let mut order = Vec::new();
    let mut done = HashSet::new();
    while order.len() < plans.len() {
        let n = order.len();
        for (i, p) in plans.iter().enumerate() {
            if !done.contains(&p.m.database) && p.needs.iter().all(|name| done.contains(name)) {
                order.push(i);
                done.insert(&p.m.database);
            }
        }
        ensure!(
            order.len() > n,
            "cycle between retained tables: use fresh tables for a cyclic restore"
        );
    }
    Ok(order)
}

pub fn run(configs: &[Config]) -> Result<u64> {
    let start = Instant::now();
    let direct = configs[0].source.is_some();
    let mut group = if direct {
        copy::plan(configs)?
    } else {
        read_group(configs)?
    };
    let input_time = start.elapsed();
    let mut c = configs[0].connect()?;
    match configs[0].foreign_key_checks {
        ForeignKeyChecks::Off => eprintln!(
            "target foreign_key_checks=off: restoring foreign keys without checking for orphan rows"
        ),
        ForeignKeyChecks::On => eprintln!("target foreign_key_checks=on"),
    }
    let is_wb = names::bind(&mut c, &mut group, configs)? == names::Target::Wodenbase;
    ensure!(!direct || is_wb, "copy requires a Wodenbase destination");
    let mut members = foreign::Members::new();
    if group.len() > 1 {
        for (m, cfg) in group.iter().zip(configs) {
            for t in &m.tables {
                members.insert((&m.database, &t.name), (t, m, cfg));
            }
        }
    }
    let mut auth = auth::Plan::collect(&mut c, configs, &group)?;
    auth.check(&mut c)?;
    let mut plans = configs
        .iter()
        .zip(&group)
        .map(|(cfg, m)| prepare(&mut c, cfg, m, is_wb, &members))
        .collect::<Result<Vec<_>>>()?;
    let order = restore_order(&plans)?;
    views::preflight(&mut c, configs, &group)?;
    // All manifests, accounts, conflicts and dependencies must pass before
    // the first mutating command, including when --on-existing=drop.
    for p in &plans {
        if is_wb && p.pre.existing_db {
            domain::check_target(&mut c, p.m)?;
        }
    }
    spatial::check(
        &mut c,
        plans.iter().map(|p| (p.m, &p.pre.skip)),
        is_wb,
        configs[0].create_missing_srs,
    )?;
    for p in &plans {
        if !p.pre.existing_db {
            checked(&mut c, &p.m.create_db.statement(&p.cfg.dir)?).context("creating database")?;
        }
    }
    for p in &plans {
        if is_wb && !p.pre.existing_db {
            domain::check_target(&mut c, p.m)?;
        }
        if let Some(defaults) = &p.defaults {
            defaults.check_alter(&mut c, &p.pre.create)?;
        }
    }
    // Protect the entire group, including generated tables in a newly
    // created sibling schema, before any existing object is changed.
    let protect_group = plans.iter().any(|p| {
        p.m.tables.iter().any(Table::has_encoded_text)
            || !p.pre.drop_objects.is_empty()
            || p.m
                .tables
                .iter()
                .enumerate()
                .any(|(i, t)| !p.pre.skip.contains(&i) && p.pre.tables.contains(&t.name))
    });
    if !direct {
        // Direct copy only creates fresh tables. There are no file parts
        // to stage; their computed values are checked during full readback.
        for p in &plans {
            generated::preflight(&mut c, p, protect_group)?;
        }
    }
    for p in &plans {
        let input = if direct {
            "direct stream".to_owned()
        } else {
            format!("{} parts", p.m.parts.len())
        };
        eprintln!(
            "preflight passed for {}: {input}, LOCAL INFILE={}",
            p.m.database, p.local
        );
    }
    auth.create(&mut c)?;
    for p in &plans {
        c.query_drop(format!("USE {}", ident(&p.m.database)))?;
        for o in p.pre.drop_objects.iter().rev() {
            checked(&mut c, &format!("DROP {} {}", o.kind, ident(&o.name)))?;
        }
        for sql in &p.detach {
            // ALTER revalidates defaults on the old table, whose columns
            // can differ from the incoming definition.
            calendar_mode(&mut c, |c| checked(c, sql))
                .context("detaching selected foreign key before DROP")?;
        }
    }
    let slots = database_slots(
        configs[0].threads,
        plans.len(),
        plans.iter().any(|p| !p.needs.is_empty()),
    );
    let slots = if direct {
        slots.min(copy::MAX_LARGE_TABLES)
    } else {
        slots
    };
    let mut total = 0u64;
    let mut index_time = std::time::Duration::ZERO;
    if !is_wb && plans.len() > 1 && plans.iter().all(|p| p.needs.is_empty()) {
        for p in &mut plans {
            c.query_drop(format!("USE {}", ident(&p.m.database)))?;
            let (n, _) = populate(&mut c, p, p.cfg, 1, true)?;
            total = total.checked_add(n).context("row count overflow")?;
        }
        graph::run_group(&configs[0], &plans)?;
        let indexing = Instant::now();
        for p in &mut plans {
            build_indexes(&mut c, p, p.cfg, 1)?;
        }
        index_time = indexing.elapsed();
    } else if slots > 1 {
        // Each group worker uses its connection as the database coordinator.
        // Reserve it from the same --threads budget as the file readers.
        let workers = configs[0].threads / slots - 1;
        eprintln!("group: {slots} concurrent databases, {} file workers each; index builds overlap the write phase",workers);
        let work: Vec<_> = plans.iter_mut().collect();
        let counts = parallel_limit(&configs[0], slots, work, |conn, p| {
            conn.query_drop(format!("USE {}", ident(&p.m.database)))?;
            let mut local = p.cfg.clone();
            local.threads = workers;
            let (n, _) = populate(conn, p, &local, slots, false)
                .with_context(|| format!("loading database {}", p.m.database))?;
            Ok(n)
        })?;
        for n in counts {
            total = total.checked_add(n).context("row count overflow")?;
        }
    } else {
        for i in order {
            let p = &mut plans[i];
            c.query_drop(format!("USE {}", ident(&p.m.database)))?;
            let (n, duration) = populate(&mut c, p, p.cfg, 1, false)
                .with_context(|| format!("loading database {}", p.m.database))?;
            total = total.checked_add(n).context("row count overflow")?;
            index_time += duration;
        }
    }
    let data_done = start.elapsed() - index_time;
    for p in &plans {
        c.query_drop(format!("USE {}", ident(&p.m.database)))?;
        if !p.constraints.is_empty() {
            for (i, _, keys) in &p.constraints {
                let t = &p.m.tables[*i];
                for fk in keys {
                    with_calendar(&mut c, t, |c| {
                        checked(c, &format!("ALTER TABLE {} ADD {}", ident(&t.name), fk))
                    })
                    .with_context(|| {
                        let action = match p.cfg.foreign_key_checks {
                            ForeignKeyChecks::On => "validating",
                            ForeignKeyChecks::Off => "adding",
                        };
                        format!("{action} foreign key on {}.{}", p.m.database, t.name)
                    })?;
                }
            }
        }
        for seq in &p.sequences {
            seq.finish(&mut c)?;
        }
        for o in p.pre.create.iter().filter(|o| o.kind == sequence::KIND) {
            sequence::verify(&mut c, &p.m.database, o, p.cfg)?;
        }
    }
    let ready = start.elapsed();
    eprintln!(
        "data committed in {:.6}s; indexes ready in {:.6}s; completing verification",
        data_done.as_secs_f64(),
        ready.as_secs_f64()
    );
    if !direct {
        eprintln!(
            "verified {} tables during load",
            plans.iter().map(|p| p.read_back.len()).sum::<usize>()
        );
    }
    if direct {
        let copied: Vec<_> = plans
            .iter()
            .map(|p| (p.m, p.pre.expected.as_slice()))
            .collect();
        diff::run(configs, Some(&copied))?;
    }
    for p in &plans {
        let remaining = (0..p.m.tables.len())
            .filter(|i| !p.pre.skip.contains(i))
            .collect();
        verify_tables(p.cfg, &mut c, p.m, &p.pre.expected, remaining, &p.read_back)?;
    }
    let verified = start.elapsed();
    let input = if direct { "source_metadata" } else { "files" };
    eprintln!(
        "phase seconds: {input}={:.6} setup_and_write={:.6} indexes={:.6} readback={:.6}",
        input_time.as_secs_f64(),
        (data_done - input_time).as_secs_f64(),
        (ready - data_done).as_secs_f64(),
        (verified - ready).as_secs_f64()
    );
    let mut programs = vec![];
    let mut late = vec![];
    for p in &plans {
        for &o in &p.pre.create {
            let item = Pending {
                cfg: p.cfg,
                db: &p.m.database,
                object: o,
                positioned: if o.kind == "TRIGGER" {
                    p.pre.positioned.get(&o.name).map(String::as_str)
                } else {
                    None
                },
                defaults: p.defaults.as_ref(),
            };
            match o.kind.as_str() {
                sequence::KIND => (),
                "TRIGGER" | "EVENT" => late.push(item),
                _ => programs.push(item),
            }
        }
    }
    restore_objects(&mut c, programs)?;
    restore_objects(&mut c, late)?;
    auth.grant(&mut c)?;
    auth.verify(&mut c)?;
    for p in &plans {
        verify_objects(&mut c, p.m, p.cfg)?;
    }
    auth.activate(&mut c)?;
    Ok(total)
}

fn database_slots(threads: usize, databases: usize, ordered: bool) -> usize {
    if ordered {
        return 1;
    }
    // With at least three file workers per coordinator, Wodenbase can use
    // its ordered index feed. Use smaller teams only for small budgets.
    databases.min((threads / 4).max(1))
}

fn populate(
    c: &mut Conn,
    p: &mut Restore<'_>,
    cfg: &Config,
    slots: usize,
    shared_mysql: bool,
) -> Result<(u64, std::time::Duration)> {
    let m = p.m;
    let db = &m.database;
    let quoted = ident(db);
    let tables = &p.pre.tables;
    let skip = &p.pre.skip;
    let expected = &mut p.pre.expected;
    let levels = std::mem::take(&mut p.levels);
    let is_wb = p.is_wb;
    let local = p.local;
    let wb = local && is_wb;
    let constraints = &p.constraints;
    let external = &p.external;
    for group in levels.iter().rev() {
        for &i in group {
            let t = &m.tables[i];
            if !tables.contains(&t.name) {
                continue;
            }
            let op = match cfg.existing {
                Existing::Drop => "DROP",
                Existing::Truncate => "TRUNCATE",
                _ => continue,
            };
            eprintln!("{op} TABLE {}", t.name);
            let counter = if cfg.existing == Existing::Truncate {
                table_options::parse(&t.ddl.statement(&cfg.dir)?)?.next_id
            } else {
                None
            };
            checked(c, &format!("{op} TABLE {}", ident(&t.name)))?;
            if let Some(next) = counter.filter(|n| *n > 1) {
                with_calendar(c, t, |c| {
                    checked(
                        c,
                        &format!("ALTER TABLE {} AUTO_INCREMENT = {next}", ident(&t.name)),
                    )
                })
                .with_context(|| format!("restoring AUTO_INCREMENT on {}", t.name))?;
            }
        }
    }
    for seq in &p.sequences {
        seq.create(c)?;
    }
    let mut total = 0;
    let mut by_table = vec![Vec::new(); m.tables.len()];
    for p in &m.parts {
        if skip.contains(&p.table) {
            continue;
        }
        expected[p.table].0 += p.rows;
        expected[p.table].1 = expected[p.table].1.wrapping_add(p.digest);
        total += p.rows;
        if !shared_mysql {
            by_table[p.table].push(p);
        }
    }
    let mut indexes = vec![];
    let mut streaming = vec![None; m.tables.len()];
    let deferred_tables: HashSet<_> = constraints.iter().map(|(id, _, _)| *id).collect();
    let referenced: HashSet<_> = m
        .tables
        .iter()
        .enumerate()
        .filter(|(id, _)| !deferred_tables.contains(id))
        .flat_map(|(_, t)| t.parents.iter())
        .collect();
    if !constraints.is_empty() {
        eprintln!(
            "loading fresh tables before adding {} foreign keys",
            constraints.iter().map(|x| x.2.len()).sum::<usize>()
        );
    }
    for &i in levels.iter().flatten() {
        let t = &m.tables[i];
        if tables.contains(&t.name) && cfg.existing != Existing::Drop {
            continue;
        }
        let mut ddl = if let Some((_, base, _)) = constraints.iter().find(|x| x.0 == i) {
            base.clone()
        } else {
            t.ddl.statement(&cfg.dir)?
        };
        if !is_wb {
            ddl = schema::mysql_table_ddl(&ddl);
        }
        let mut deferred = false;
        if t.rows >= copy::LARGE_ROWS && !referenced.contains(&t.name) {
            if let Some((base, alter)) = schema::defer_indexes(&t.name, &ddl) {
                ddl = base;
                indexes.push((i, alter));
                deferred = true;
            }
        }
        // An isolated new table can be created and bulk-loaded on the same
        // worker. Avoid a serial DDL barrier for many independent tables.
        if wb
            && cfg.source.is_none()
            && cfg.threads > 1
            && t.rows >= 10_000
            && !external.contains(&i)
            && (t.parents.is_empty() || deferred_tables.contains(&i))
            && !referenced.contains(&t.name)
            && !t.columns.is_empty()
            && t.json_paths.is_empty()
            && !t.has_domains()
            && !t.columns.iter().any(|col| col.hex_input() || col.spatial())
        {
            // Wodenbase dedicates one worker to the ordered integer index
            // feed only at degree >= 3. This is separate from client slots.
            let ordered_key = t.split_key.is_some()
                && (t.indexes.len() == 1
                    || deferred
                        && !t
                            .indexes
                            .iter()
                            .any(|(name, _, _, non_unique)| name != "PRIMARY" && *non_unique == 0));
            streaming[i] = Some((ddl, ordered_key));
        } else {
            with_calendar(c, t, |c| checked(c, &ddl))
                .with_context(|| format!("creating table {}", t.name))?;
            eprintln!("created table {}", t.name);
        }
    }
    p.indexes = indexes;
    if shared_mysql {
        return Ok((total, std::time::Duration::ZERO));
    }
    let mut read_back = HashSet::new();
    let mut levels = levels;
    if !is_wb && cfg.threads > 1 && levels.len() > 1 && constraints.is_empty() {
        graph::run(cfg, m, &by_table, local)?;
        levels.clear();
    }
    for mut group in levels {
        group.sort_by_key(|&i| Reverse(m.tables[i].rows));
        if let Some(source) = cfg.source.as_deref() {
            let jobs = copy::schedule(m, group, cfg.threads, slots, local);
            let workers = jobs.workers;
            let jobs = Mutex::new(jobs);
            let results = parallel_queue(
                cfg,
                workers,
                |worker| jobs.lock().unwrap().claim(worker),
                |c, (i, readers), failed| {
                    let t = &m.tables[i];
                    c.query_drop(format!("USE {quoted}"))?;
                    let contents = with_calendar(c, t, |c| {
                        copy::table(c, source, m, t, local, readers, failed)
                    })
                    .with_context(|| format!("copying {db}.{}", t.name))?;
                    Ok((i, contents))
                },
            )?;
            for (i, contents) in results {
                expected[i] = contents;
                total = total
                    .checked_add(contents.0)
                    .context("row count overflow")?;
            }
            continue;
        }
        let mut jobs = Vec::new();
        let workers = if group.iter().all(|&i| streaming[i].is_some()) {
            wave_limit(cfg.threads, group.iter().map(|&i| m.tables[i].rows))
        } else {
            cfg.threads
        };
        let degree = (cfg.threads / group.len().min(workers)).clamp(2, 16);
        let quoted_tables = group
            .iter()
            .filter(|&&i| streaming[i].is_some() && by_table[i].iter().any(|p| p.quoted))
            .count();
        let lanes = (cfg.threads / quoted_tables.max(1)).clamp(1, 4);
        let mut parse_lanes = vec![1; m.tables.len()];
        let mut spare = cfg.threads.saturating_sub(quoted_tables * lanes);
        for &i in &group {
            if streaming[i].is_some() && by_table[i].iter().any(|p| p.quoted) {
                let extra = spare.min(4 - lanes);
                parse_lanes[i] = lanes + extra;
                spare -= extra;
            }
        }
        for i in group {
            let parts = &by_table[i];
            if streaming[i].is_some() {
                jobs.push((0, i, None));
            } else {
                jobs.extend(parts.iter().enumerate().map(|(seq, &p)| (seq, i, Some(p))));
            }
        }
        // Preserve descending table size at each position in the range queue.
        // A single large table must not occupy all slots before another starts.
        jobs.sort_by_key(|(seq, _, _)| *seq);
        eprintln!(
            "load: {} jobs, at most {workers} workers, base LOAD degree {degree}, {quoted_tables} quoted streams, {lanes} base parser lanes",
            jobs.len()
        );
        // Only isolated tables filled in one atomic statement are eligible.
        // Use spare client slots during the second wave to read back the
        // first completed tables. Join before any ALTER or dependent DDL.
        let overlap = (cfg.threads - workers).min(jobs.len().saturating_sub(workers));
        let early = std::thread::scope(|scope| -> Result<Vec<usize>> {
            let checks = Mutex::new(Vec::with_capacity(overlap));
            parallel_limit(cfg, workers, jobs, |c, (_, i, part)| {
                if let Some(p) = part {
                    return write(c, cfg, m, p, local)
                        .with_context(|| format!("loading {}", p.file.path));
                }
                let t = &m.tables[i];
                c.query_drop(format!("USE {quoted}"))?;
                let (ddl, ordered_key) =
                    streaming[i].as_ref().context("missing table definition")?;
                let degree = if *ordered_key && cfg.threads >= 3 {
                    degree.max(3)
                } else {
                    degree
                };
                with_calendar(c, t, |c| {
                    checked(c, ddl).with_context(|| format!("creating table {}", t.name))?;
                    eprintln!("created table {} (LOAD degree {degree})", t.name);
                    let files = by_table[i]
                        .iter()
                        .map(|p| (p.file.clone(), p.quoted))
                        .collect();
                    let n = infile(c, t, &cfg.dir, files, Some(degree), parse_lanes[i])
                        .with_context(|| {
                            format!("autocommit LOAD {}: inspect target before retry", t.name)
                        })?;
                    ensure!(n == t.rows, "{}: committed {n} of {} rows", t.name, t.rows);
                    eprintln!(
                        "committed {} ({} parts, {n} rows)",
                        t.name,
                        by_table[i].len()
                    );
                    Ok(())
                })?;
                if overlap > 0 {
                    let mut handles = checks.lock().unwrap();
                    if handles.len() < overlap {
                        let target = expected[i];
                        handles.push(scope.spawn(move || -> Result<Option<usize>> {
                            let result = cfg
                                .connect()
                                .and_then(|mut conn| verify_one(&mut conn, db, t, target));
                            match result {
                                Ok(()) => Ok(Some(i)),
                                Err(e) if memory_pressure(&e) => Ok(None),
                                Err(e) => Err(e),
                            }
                            .inspect_err(worker_error)
                        }));
                    }
                }
                Ok(())
            })?;
            let mut done = Vec::new();
            for handle in checks.into_inner().unwrap() {
                if let Some(i) = handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("readback worker panicked"))??
                {
                    done.push(i);
                }
            }
            Ok(done)
        })?;
        read_back.extend(early);
    }
    p.read_back = read_back;
    let indexing = Instant::now();
    build_indexes(c, p, cfg, slots)?;
    Ok((total, indexing.elapsed()))
}

fn build_indexes(c: &mut Conn, p: &mut Restore<'_>, cfg: &Config, slots: usize) -> Result<()> {
    let mut indexes = std::mem::take(&mut p.indexes);
    if indexes.is_empty() {
        return Ok(());
    }
    let m = p.m;
    let db = &m.database;
    let quoted = ident(db);
    let constraints = &p.constraints;
    let external = &p.external;
    let read_back = &mut p.read_back;
    let expected = &p.pre.expected;
    let is_wb = p.is_wb;
    indexes.sort_by_key(|(i, _)| Reverse(m.tables[*i].rows));
    let limit = wave_limit(cfg.threads, indexes.iter().map(|(i, _)| m.tables[*i].rows));
    // Only large tables defer secondary indexes. Keep the same I/O
    // bound when one schema builds indexes while another is still copying.
    let limit = if cfg.source.is_some() {
        limit.min(copy::MAX_LARGE_TABLES / slots)
    } else {
        limit
    };
    let budget = ddl_buffer_size(limit.min(indexes.len()) * slots);
    let tune_ddl = if !is_wb && budget > 0 {
        c.query_first::<(String, String), _>(
            "SHOW SESSION VARIABLES LIKE 'innodb_ddl_buffer_size'",
        )?
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .is_some_and(|n| n < budget)
    } else {
        false
    };
    if tune_ddl {
        eprintln!("InnoDB DDL buffer: {budget} bytes per active index builder");
    }
    // With balanced DDL waves the spare slots can verify the first
    // completed tables while the other index builders run. Do not start a
    // read on a table with dependent DDL or any remaining writes.
    let spare = if !is_wb && constraints.is_empty() && indexes.len() > limit {
        cfg.threads.saturating_sub(limit).min(indexes.len() - limit)
    } else {
        0
    };
    let during_ddl = std::thread::scope(|scope| -> Result<Vec<usize>> {
        let checks = Mutex::new(Vec::with_capacity(spare));
        parallel_limit(cfg, limit, indexes, |c, (i, alter)| {
            if tune_ddl {
                c.query_drop(format!("SET SESSION innodb_ddl_buffer_size={budget}"))?;
            }
            c.query_drop(format!("USE {quoted}"))?;
            let t = &m.tables[i];
            with_calendar(c, t, |c| checked(c, &alter))
                .with_context(|| format!("building indexes on {}", t.name))?;
            if spare > 0
                && t.parents.is_empty()
                && !external.contains(&i)
                && !read_back.contains(&i)
            {
                let mut checks = checks.lock().unwrap();
                if checks.len() < spare {
                    let target = expected[i];
                    checks.push(scope.spawn(move || -> Result<usize> {
                        cfg.connect()
                            .and_then(|mut conn| verify_one(&mut conn, db, t, target))
                            .map(|()| i)
                            .inspect_err(worker_error)
                    }));
                }
            }
            Ok(())
        })?;
        checks
            .into_inner()
            .unwrap()
            .into_iter()
            .map(|task| {
                task.join()
                    .map_err(|_| anyhow::anyhow!("index-phase readback worker panicked"))?
            })
            .collect()
    })?;
    if !during_ddl.is_empty() {
        eprintln!(
            "verified {} tables during index construction",
            during_ddl.len()
        );
    }
    read_back.extend(during_ddl);
    Ok(())
}

fn verify_objects(c: &mut Conn, m: &Manifest, cfg: &Config) -> Result<()> {
    let mut aliases = triggers::Aliases::new();
    if !m.objects.is_empty() {
        c.query_drop(format!("USE {}", ident(&m.database)))?;
        let mut actual = schema::inventory(c, &m.database, m.target)?;
        aliases = triggers::resolve(c, m, &mut actual)?;
        let identities: HashSet<_> = actual.iter().map(|(k, n, d)| (k, n, d)).collect();
        for o in &m.objects {
            ensure!(
                identities.contains(&(&o.kind, &o.name, &o.definer)),
                "missing or mismatched {} {}",
                o.kind,
                o.name
            );
        }
        for o in m.objects.iter().filter(|o| o.kind != sequence::KIND) {
            definition::verify_object(c, &m.database, o, cfg, m.target)
                .with_context(|| format!("verifying {} {}", o.kind, o.name))?;
        }
        views::verify(c, m)?;
    }
    triggers::verify(c, m, cfg, &aliases)
}

/// Compare both standalone loads and third-party restores with the same manifest.
pub fn verify(configs: &[Config]) -> Result<u64> {
    let mut group = read_group(configs)?;
    let mut c = configs[0].connect()?;
    let is_wb = names::bind(&mut c, &mut group, configs)? == names::Target::Wodenbase;
    let skip = HashSet::new();
    spatial::check(&mut c, group.iter().map(|m| (m, &skip)), is_wb, false)?;
    auth::Plan::collect(&mut c, configs, &group)?.verify(&mut c)?;
    configs.iter().zip(&group).try_fold(0u64, |sum, (cfg, m)| {
        sum.checked_add(verify_database(cfg, &mut c, m)?)
            .context("row count overflow")
    })
}

fn verify_database(cfg: &Config, c: &mut Conn, m: &Manifest) -> Result<u64> {
    let mut expected = vec![(0, 0u128); m.tables.len()];
    for p in &m.parts {
        let (n, hash) = &mut expected[p.table];
        *n += p.rows;
        *hash = hash.wrapping_add(p.digest);
    }
    verify_tables(
        cfg,
        c,
        m,
        &expected,
        (0..m.tables.len()).collect(),
        &HashSet::new(),
    )?;
    verify_objects(c, m, cfg)?;

    if m.objects.iter().any(|o| o.kind == sequence::KIND) {
        c.query_drop(format!("USE {}", ident(&m.database)))?;
        for o in m.objects.iter().filter(|o| o.kind == sequence::KIND) {
            sequence::verify(c, &m.database, o, cfg)?;
        }
    }
    Ok(expected.iter().map(|e| e.0).sum())
}

fn verify_one(c: &mut Conn, db: &str, t: &Table, expected: Contents) -> Result<()> {
    compare_contents(t, scan(c, db, t)?, expected)
}

fn compare_contents(t: &Table, actual: Contents, expected: Contents) -> Result<()> {
    ensure!(
        actual == expected,
        "content mismatch: {} (expected {} rows, read {})",
        t.name,
        expected.0,
        actual.0
    );
    Ok(())
}

fn verify_tables(
    cfg: &Config,
    c: &mut Conn,
    m: &Manifest,
    expected: &[Contents],
    mut remaining: Vec<usize>,
    read_back: &HashSet<usize>,
) -> Result<()> {
    let db = &m.database;
    remaining.sort_by_key(|&i| Reverse(m.tables[i].rows));
    c.query_drop(format!("USE {}", ident(db)))?;
    let indexes = schema::indexes(c, db)?;
    let mut columns = schema::schema_columns(c, db)?;
    let mut keys = foreign::inventory(c, db)?;
    let collations = collation::Collations::read(c, db)?;
    collations.database(c, db, &m.create_db.statement(&cfg.dir)?)?;
    for &i in &remaining {
        let t = &m.tables[i];
        let actual = schema::parse_columns(&t.name, columns.remove(&t.name).unwrap_or_default())?;
        ensure!(
            actual.writable == t.columns,
            "writable column mismatch: {} expected {:?}, found {:?}",
            t.name,
            t.columns,
            actual.writable
        );
        ensure!(
            actual.generated == t.generated,
            "generated column definition mismatch: {} expected {:?}, found {:?}",
            t.name,
            t.generated,
            actual.generated
        );
        let ddl = t.ddl.statement(&cfg.dir)?;
        let required = foreign::bound(m, &ddl)?;
        let actual = keys.remove(&t.name).unwrap_or_default();
        ensure!(
            actual == required,
            "foreign key dependency mismatch: {} expected {:?}, found {:?}",
            t.name,
            required,
            actual
        );
        ensure!(
            t.indexes == indexes.get(&t.name).cloned().unwrap_or_default(),
            "index mismatch: {}",
            t.name
        );
        collations.table(&t.name, &ddl)?;
        let check_counter =
            matches!(cfg.command, config::Command::Verify) || cfg.existing != Existing::Append;
        definition::verify_table(c, t, &ddl, check_counter)?;
    }
    // Direct copies already compared live rows (and any differences)
    // against a fresh source scan. Keep the schema checks above.
    if cfg.source.is_some() {
        return Ok(());
    }
    remaining.retain(|i| !read_back.contains(i));
    if cfg.threads > 1
        && remaining
            .iter()
            .any(|&i| m.tables[i].split_key.is_some() && expected[i].0 >= 1_000_000)
        && c.query_first::<String, _>("SELECT VERSION()")?
            .is_some_and(|v| !v.to_lowercase().contains("wodenbase"))
    {
        return verify_ranges(cfg, c, m, expected, &remaining);
    }
    let mut limit = wave_limit(cfg.threads, remaining.iter().map(|&i| m.tables[i].rows));
    // Retain completed tables. A scan returning ER_OUTOFMEMORY has no side
    // effects, so it can be restarted from row zero on a new connection.
    // Never retry a write, a mismatched digest or a transport failure here.
    while !remaining.is_empty() {
        let verify = |conn: &mut Conn, i: usize| verify_one(conn, db, &m.tables[i], expected[i]);
        let retry = parallel_limit(cfg, limit, remaining, |conn, i| match verify(conn, i) {
            Ok(()) => Ok(None),
            Err(err) if limit > 1 && memory_pressure(&err) => Ok(Some(i)),
            Err(err) => Err(err.context(format!("verifying {}", m.tables[i].name))),
        })?;
        remaining = retry.into_iter().flatten().collect();
        if !remaining.is_empty() {
            limit = (limit / 2).max(1);
            eprintln!(
                "server memory pressure (1037): retrying {} read-only scans with {limit} workers",
                remaining.len()
            );
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
    }
    Ok(())
}

#[test]
fn balanced_workers() {
    assert_eq!(wave_limit(8, [10_000_000; 10].into_iter()), 5);
    assert_eq!(wave_limit(8, [1, 1, 1, 60, 100].into_iter()), 8);
    assert_eq!(wave_limit(8, [100; 16].into_iter()), 8);
    assert_eq!(wave_limit(1, [100; 16].into_iter()), 1);
    assert_eq!(wave_limit(8, std::iter::empty()), 8);
}

fn memory_pressure(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<mysql::Error>(),Some(mysql::Error::MySqlError(e)) if e.code==1037)
}

#[test]
fn retry_only_a_typed_memory_error() {
    let make = |code| {
        anyhow::Error::new(mysql::Error::MySqlError(mysql::MySqlError {
            code,
            state: "HY001".into(),
            message: "test".into(),
        }))
    };
    assert!(memory_pressure(&make(1037).context("verify")));
    assert!(!memory_pressure(&make(1062)));
    assert!(!memory_pressure(&anyhow::anyhow!(
        "mismatch reading 1037 rows"
    )));
}

// Apply only to our disposable ALTER sessions, leaving global server settings
// and user-provided larger defaults alone. Keep the combined budget bounded.
fn ddl_buffer_size(builders: usize) -> usize {
    if builders == 0 {
        return 0;
    }
    (256 / builders).min(64) * 1024 * 1024
}

// Partition the target, never the source. Include the unbounded ends to
// catch extra keys even when a restored table's distribution has changed.
// The matched primary index excludes NULL and gives disjoint range scans.
fn verification_ranges(key: &str, lo: i128, hi: i128, parts: usize) -> Vec<String> {
    if hi <= lo || parts < 2 {
        return vec![String::new()];
    }
    let width = (hi - lo) / parts as i128 + 1;
    let mut filters = Vec::new();
    let mut a = lo;
    while a <= hi {
        let b = a + width;
        let p = match (a == lo, b > hi) {
            (true, true) => String::new(),
            (true, false) => format!(" WHERE {key}<{b}"),
            (false, true) => format!(" WHERE {key}>={a}"),
            (false, false) => format!(" WHERE {key}>={a} AND {key}<{b}"),
        };
        filters.push(p);
        a = b;
    }
    filters
}

fn verify_ranges(
    cfg: &Config,
    c: &mut Conn,
    m: &Manifest,
    expected: &[Contents],
    remaining: &[usize],
) -> Result<()> {
    let db = &m.database;
    let mut jobs = Vec::new();
    for &i in remaining {
        let t = &m.tables[i];
        let mut predicates = vec![String::new()];
        if let Some(key) = t.split_key.as_ref().filter(|key| {
            expected[i].0 >= 1_000_000
                && t.indexes.iter().any(|(idx, pos, col, _)| {
                    idx == "PRIMARY" && *pos == 1 && col.as_ref() == Some(key)
                })
        }) {
            let k = ident(key);
            let bounds = format!(
                "SELECT MIN({k}),MAX({k}) FROM {}.{}",
                ident(db),
                ident(&t.name)
            );
            if let Some((Some(lo), Some(hi))) =
                c.query_first::<(Option<String>, Option<String>), _>(bounds)?
            {
                let count = expected[i]
                    .0
                    .div_ceil(500_000)
                    .min((cfg.threads * 4) as u64);
                predicates = verification_ranges(&k, lo.parse()?, hi.parse()?, count as usize);
            }
        }
        jobs.extend(
            predicates
                .into_iter()
                .enumerate()
                .map(|(ordinal, p)| (ordinal, i, p)),
        );
    }
    jobs.sort_by_key(|(n, _, _)| *n);
    eprintln!(
        "verifying {} tables in {} reads",
        remaining.len(),
        jobs.len()
    );
    let results = parallel(cfg, jobs, |worker, (_, i, p)| {
        let data = scan_where(worker, db, &m.tables[i], &p)
            .with_context(|| format!("reading back {}", m.tables[i].name))?;
        Ok((i, data))
    })?;
    let mut actual = vec![(0u64, 0u128); m.tables.len()];
    for (i, (rows, digest)) in results {
        actual[i].0 = actual[i]
            .0
            .checked_add(rows)
            .context("row count overflow")?;
        actual[i].1 = actual[i].1.wrapping_add(digest);
    }
    for &i in remaining {
        ensure!(
            actual[i] == expected[i],
            "content mismatch: {} (expected {} rows, read {})",
            m.tables[i].name,
            expected[i].0,
            actual[i].0
        );
    }
    Ok(())
}

#[test]
fn check_ranges_and_index_budget() {
    assert_eq!(
        verification_ranges("id", -2, 2, 3),
        [" WHERE id<0", " WHERE id>=0 AND id<2", " WHERE id>=2"]
    );
    assert_eq!(verification_ranges("id", 1, 1, 32), [""]);
    assert_eq!(
        verification_ranges("id", 0, u64::MAX as i128, 2),
        [
            " WHERE id<9223372036854775808",
            " WHERE id>=9223372036854775808"
        ]
    );
    for i in 0..=256 {
        assert!(ddl_buffer_size(i) * i <= 256 * 1024 * 1024);
    }
}

#[test]
fn group_slots_bound_worker_connections() {
    for n in 1..=256 {
        for dbs in 1..=17 {
            let slots = database_slots(n, dbs, false);
            assert!((1..=dbs).contains(&slots));
            assert_eq!(database_slots(n, dbs, true), 1);
            if slots > 1 {
                let workers = n / slots - 1;
                assert!(workers >= 3 && (workers + 1) * slots <= n);
            }
        }
    }
}
