use super::*;
use std::collections::VecDeque;

pub(super) struct Worker {
    pub source: Conn,
    pub target: Conn,
    pub equal: u64,
    pub staged: Vec<Stage>,
    rows: Spool,
}

pub(super) struct Stage {
    pub table: usize,
    pub changes: Counts,
    events: Block,
    rows: Block,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Delete,
    Upsert,
    Verify,
}

fn batch(t: &Work, events: &Mutex<Spool>, block: Block) -> Result<Batch> {
    let bytes = events.lock().unwrap().read(block)?;
    let values = serde_json::Deserializer::from_slice(&bytes)
        .into_iter::<Value>()
        .collect::<serde_json::Result<_>>()?;
    Batch::new(t.plan.clone(), values)
}

impl Worker {
    pub fn new(cfg: &Config) -> Result<Self> {
        let mut source = cfg.source.as_deref().context("missing source")?.connect()?;
        let mut target = cfg.connect()?;
        source.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
        source.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")?;
        target.query_drop("SET SESSION foreign_key_checks=1")?;
        target.query_drop(
            "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES'",
        )?;
        target.query_drop("START TRANSACTION")?;
        Ok(Self {
            source,
            target,
            equal: 0,
            staged: Vec::new(),
            rows: Spool::default(),
        })
    }

    pub fn preflight(
        &mut self,
        cfg: &Config,
        tables: &[Work],
        file: &Mutex<Spool>,
        jobs: &Mutex<VecDeque<(usize, Block)>>,
    ) -> Result<()> {
        let mut local = Vec::new();
        loop {
            let job = local.pop().or_else(|| jobs.lock().unwrap().pop_front());
            let Some((table, events)) = job else {
                return Ok(());
            };
            let t = &tables[table];
            let mut b = batch(t, file, events)?;
            if let Err(err) = b.validate(cfg, &mut self.source, &mut self.target, &mut self.equal) {
                if err.is::<lookup::Split>() {
                    let bytes = file.lock().unwrap().read(events)?;
                    let [left, right] = events.split(&bytes)?;
                    local.push((table, right));
                    local.push((table, left));
                    continue;
                }
                return Err(err.context(format!(
                    "preflight {}.{}",
                    t.plan.target_db, t.plan.table.name
                )));
            }
            if b.changes.total() != 0 {
                let rows = if cfg.dry_run {
                    Block::default()
                } else {
                    self.rows.append(&b.encode()?)?
                };
                self.staged.push(Stage {
                    table,
                    changes: b.changes,
                    events,
                    rows,
                });
            }
        }
    }

    pub fn apply(
        &mut self,
        tables: &[Work],
        order: &[usize],
        file: &Mutex<Spool>,
        action: Action,
    ) -> Result<()> {
        let mut rank = vec![0; order.len()];
        for (i, &t) in order.iter().enumerate() {
            rank[t] = if matches!(action, Action::Delete) {
                order.len() - i
            } else {
                i
            };
        }
        self.staged.sort_by_key(|s| rank[s.table]);
        for stage in &self.staged {
            match action {
                Action::Delete if stage.changes.delete == 0 => continue,
                Action::Upsert if stage.changes.insert + stage.changes.update == 0 => continue,
                _ => {}
            }
            let mut b = batch(&tables[stage.table], file, stage.events)?;
            b.restore(&self.rows.read(stage.rows)?)?;
            b.changes = stage.changes;
            match action {
                Action::Delete => b.delete(&mut self.target)?,
                Action::Upsert => b.upsert(&mut self.target)?,
                Action::Verify => b.verify(&mut self.target)?,
            }
        }
        Ok(())
    }
}
