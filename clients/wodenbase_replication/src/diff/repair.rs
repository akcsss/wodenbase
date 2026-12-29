//! A report authorizes a set of differences, never SQL or replacement data.
//! Reconstruct each event from fresh rows before applying any changes.
mod lookup;
mod spool;
mod worker;
use super::*;
use lookup::Batch;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub(super) use spool::Catalog;
use spool::{Block, Groups, Spool};
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::BufReader,
};
use worker::Worker;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    differences: Catalog,
    summary: report::Summary,
}

#[derive(Default, Serialize, Clone, Copy)]
struct Counts {
    insert: u64,
    update: u64,
    delete: u64,
}
impl Counts {
    fn add(&mut self, other: Self) {
        self.insert += other.insert;
        self.update += other.update;
        self.delete += other.delete;
    }

    fn total(&self) -> u64 {
        self.insert + self.update + self.delete
    }
}

type Name = (String, String);
fn input(configs: &[Config]) -> Result<(Groups, Spool)> {
    let cfg = &configs[0];
    if let Some(path) = &cfg.input {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let report: Input = serde_json::from_reader(BufReader::with_capacity(256 * 1024, file))
            .context("invalid diff report")?;
        return report.differences.finish(report.summary);
    }
    let mut report = Report::new(cfg);
    report.capture = Some(Catalog::default());
    compare(configs, None, &mut report)?;
    report
        .capture
        .context("missing repair plan")?
        .finish(report.summary)
}

struct Work {
    plan: Arc<Plan>,
    blocks: Vec<Block>,
    changes: Counts,
}

fn prepare(
    configs: &[Config],
    source: &mut Conn,
    target: &mut Conn,
    mut groups: Groups,
) -> Result<Vec<Work>> {
    let mut batches = Vec::new();
    let mut selected = HashSet::new();
    for cfg in configs {
        let src = cfg.source.as_deref().context("missing source")?;
        source.query_drop(format!("USE {}", ident(&src.database)))?;
        let db: String = source
            .query_first("SELECT DATABASE()")?
            .context("unknown source database")?;
        ensure!(
            selected.insert(db.to_ascii_lowercase()),
            "duplicate target database"
        );
        let mut scope = cfg.clone();
        scope.tables = groups
            .keys()
            .filter(|(name, _)| *name == db)
            .map(|(_, table)| table.clone())
            .collect();
        ensure!(
            cfg.tables.is_empty()
                || scope
                    .tables
                    .iter()
                    .all(|name| cfg.tables.iter().any(|t| t.eq_ignore_ascii_case(name))),
            "diff report contains a table outside --table scope"
        );
        if scope.tables.is_empty() {
            continue;
        }
        let mut report = Report::new(cfg);
        let plans = plan::build(source, target, src, &scope, None, &mut report)?;
        ensure!(
            report.summary.issues == 0,
            "incompatible live schema in {db}"
        );
        for p in plans {
            let events = groups
                .remove(&(db.clone(), p.table.file_name().to_owned()))
                .context("source identifier does not match the report")?;
            batches.push(Work {
                plan: Arc::new(p),
                blocks: events,
                changes: Counts::default(),
            });
        }
    }
    ensure!(
        groups.is_empty(),
        "diff report contains a database or table outside the selected scope"
    );
    Ok(batches)
}

type Reference = (String, String, String, String, String, String);
type Ids = BTreeMap<Name, usize>;

fn order(c: &mut Conn, batches: &[Work], ids: &Ids, keys: Vec<Reference>) -> Result<Vec<usize>> {
    let mut parents = vec![HashSet::new(); batches.len()];
    let triggers: Vec<(String, String)> =
        c.query("SELECT EVENT_OBJECT_SCHEMA,EVENT_OBJECT_TABLE FROM information_schema.triggers")?;
    for table in triggers {
        if let Some(&i) = ids.get(&table) {
            ensure!(
                batches[i].changes.total() == 0,
                "refusing repair with target triggers on {}.{}",
                table.0,
                table.1
            );
        }
    }
    for (db, t, pdb, p, delete, update) in keys {
        let Some(&parent) = ids.get(&(pdb, p)) else {
            continue;
        };
        let changes = &batches[parent].changes;
        let cascades = |rule: &str| matches!(rule, "CASCADE" | "SET NULL" | "SET DEFAULT");
        ensure!(
            !(changes.delete > 0 && cascades(&delete) || changes.update > 0 && cascades(&update)),
            "referential actions on {} could affect rows outside the repair plan",
            batches[parent].plan.table.name
        );
        if let Some(&child) = ids.get(&(db, t)) {
            if parent != child && changes.total() > 0 && batches[child].changes.total() > 0 {
                parents[child].insert(parent);
            }
        }
    }
    let mut order = Vec::new();
    let mut done = HashSet::new();
    while order.len() < batches.len() {
        let n = order.len();
        for (i, deps) in parents.iter().enumerate() {
            if deps.is_subset(&done) && done.insert(i) {
                order.push(i);
            }
        }
        ensure!(order.len() > n, "cyclic foreign keys between repair tables");
    }
    Ok(order)
}

#[derive(Default, Serialize)]
struct ResultInfo {
    dry_run: bool,
    planned: Counts,
    applied: Counts,
    already_equal: u64,
    checked_tables: usize,
    workers: usize,
    batches: usize,
    discovery_seconds: f64,
    preflight_seconds: f64,
    write_seconds: f64,
    verification_seconds: f64,
}

fn phase(workers: &mut [Worker], f: impl Fn(&mut Worker) -> Result<()> + Sync) -> Result<()> {
    if let [worker] = workers {
        return f(worker).inspect_err(worker_error);
    }
    let failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let handles: Vec<_> = workers
            .iter_mut()
            .map(|worker| {
                scope.spawn(|| {
                    if failed.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    f(worker).inspect_err(|err| {
                        failed.store(true, Ordering::Release);
                        worker_error(err);
                    })
                })
            })
            .collect();
        let mut result = Ok(());
        for handle in handles {
            result = result.and(
                handle
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("repair worker panicked"))),
            );
        }
        result
    })
}

fn execute(
    cfg: &Config,
    workers: &mut [Worker],
    tables: &mut [Work],
    events: Spool,
    info: &mut ResultInfo,
    ids: &Ids,
    keys: Vec<Reference>,
) -> Result<()> {
    let files = Mutex::new(events);
    let jobs = Mutex::new(
        tables
            .iter_mut()
            .enumerate()
            .flat_map(|(i, t)| {
                std::mem::take(&mut t.blocks)
                    .into_iter()
                    .map(move |b| (i, b))
            })
            .collect::<std::collections::VecDeque<_>>(),
    );
    info.batches = jobs.lock().unwrap().len();
    info.workers = workers.len();
    info.checked_tables = tables.len();
    phase(workers, |worker| {
        worker.preflight(cfg, tables, &files, &jobs)
    })?;
    for worker in workers.iter() {
        info.already_equal += worker.equal;
        for stage in &worker.staged {
            tables[stage.table].changes.add(stage.changes);
            info.planned.add(stage.changes);
        }
    }
    let order = order(&mut workers[0].target, tables, ids, keys)?;
    if info.dry_run || info.planned.total() == 0 {
        return Ok(());
    }
    let start = Instant::now();
    if info.planned.delete > 0 {
        phase(workers, |w| {
            w.apply(tables, &order, &files, worker::Action::Delete)
        })?;
    }
    phase(workers, |w| {
        w.apply(tables, &order, &files, worker::Action::Upsert)
    })?;
    info.write_seconds = start.elapsed().as_secs_f64();
    let verify = Instant::now();
    phase(workers, |w| {
        w.apply(tables, &order, &files, worker::Action::Verify)
    })?;
    info.verification_seconds = verify.elapsed().as_secs_f64();
    Ok(())
}

fn repair(configs: &[Config], groups: Groups, events: Spool, info: &mut ResultInfo) -> Result<()> {
    let cfg = &configs[0];
    let start = Instant::now();
    let mut first = Worker::new(cfg)?;
    let mut tables = prepare(configs, &mut first.source, &mut first.target, groups)?;
    let ids: Ids = tables
        .iter()
        .enumerate()
        .map(|(i, t)| ((t.plan.target_db.clone(), t.plan.table.name.clone()), i))
        .collect();
    let keys: Vec<Reference> = first.target.query(
        "SELECT CONSTRAINT_SCHEMA,TABLE_NAME,UNIQUE_CONSTRAINT_SCHEMA,\
         REFERENCED_TABLE_NAME,DELETE_RULE,UPDATE_RULE FROM information_schema.referential_constraints"
    )?;
    // Keep intra-plan foreign keys, including self-references, in a
    // single transaction. Other connections cannot see uncommitted parents.
    let related = keys.iter().any(|(db, t, pdb, p, _, _)| {
        ids.contains_key(&(db.clone(), t.clone())) && ids.contains_key(&(pdb.clone(), p.clone()))
    });
    let count = if cfg.parallel && !related && tables.iter().all(|t| !t.plan.key.is_empty()) {
        cfg.threads.min(tables.iter().map(|t| t.blocks.len()).sum())
    } else {
        1
    };
    let mut workers = vec![first];
    for _ in 1..count {
        workers.push(Worker::new(cfg)?);
    }
    let result = execute(cfg, &mut workers, &mut tables, events, info, &ids, keys);
    info.preflight_seconds =
        (start.elapsed().as_secs_f64() - info.write_seconds - info.verification_seconds).max(0.);
    for w in &mut workers {
        let _ = w.source.query_drop("ROLLBACK");
    }
    if result.is_err() || info.dry_run || info.planned.total() == 0 {
        let mut rollback = Ok(());
        for w in &mut workers {
            rollback = rollback.and(w.target.query_drop("ROLLBACK"));
        }
        rollback.context("repair rollback could not be confirmed")?;
        return result.context("repair rolled back");
    }
    // No worker commits until every worker has verified its own writes.
    for (i, w) in workers.iter_mut().enumerate() {
        if let Err(err) = w.target.query_drop("COMMIT") {
            for remaining in &mut workers[i + 1..] {
                let _ = remaining.target.query_drop("ROLLBACK");
            }
            return Err(err).with_context(|| format!("repair commit outcome unknown after {i} confirmed commits; run live diff before retrying"));
        }
    }
    info.applied = info.planned;
    Ok(())
}

pub(crate) fn run(configs: &[Config]) -> Result<u64> {
    let cfg = &configs[0];
    let start = Instant::now();
    let (groups, events) = input(configs)?;
    let mut info = ResultInfo {
        dry_run: cfg.dry_run,
        discovery_seconds: start.elapsed().as_secs_f64(),
        ..Default::default()
    };
    if !groups.is_empty() {
        repair(configs, groups, events, &mut info)?;
    }
    let json = serde_json::to_string(&info)?;
    if let Some(path) = &cfg.output {
        use std::io::Write;
        let mut file =
            File::create_new(path).context("repair finished but could not create summary")?;
        writeln!(file, "{json}")?;
    } else {
        println!("{json}");
    }
    Ok(info.applied.total())
}
