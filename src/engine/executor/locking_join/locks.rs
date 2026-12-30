//! Locks survive a snapshot refresh. A pass owns only bindings to the current
//! source schemas and never carries a candidate row across a wait.
use super::Source;
use crate::parser::{LockClause, LockClauseMode, LockWaitMode};
use crate::storage::{Database, DmlRowRef, LockMode, TxnView};
use crate::types::{QueryError, Value};
use std::collections::{BTreeSet, HashSet};

use super::super::mem_budget::ScopedCharge;
use super::super::memory_footprint::hash_table_capacity_bytes;

type Origin = (usize, DmlRowRef);

pub(super) struct JoinedLocks {
    held: HashSet<Origin>,
    pub(super) skipped: HashSet<Origin>,
    newly_held: HashSet<DmlRowRef>,
    memory: ScopedCharge,
}

impl JoinedLocks {
    pub(super) fn new() -> Self {
        Self {
            held: HashSet::new(),
            skipped: HashSet::new(),
            newly_held: HashSet::new(),
            memory: ScopedCharge::new(0),
        }
    }

    fn acquired(&mut self, origin: Origin, new: bool) -> Result<(), QueryError> {
        self.held.insert(origin);
        if new {
            self.newly_held.insert(origin.1);
        }
        self.account()
    }

    fn skip(&mut self, origin: Origin) -> Result<(), QueryError> {
        self.skipped.insert(origin);
        self.account()
    }

    fn account(&mut self) -> Result<(), QueryError> {
        self.memory.cover(
            hash_table_capacity_bytes::<Origin>(self.held.capacity())
                .saturating_add(hash_table_capacity_bytes::<Origin>(self.skipped.capacity()))
                .saturating_add(hash_table_capacity_bytes::<DmlRowRef>(
                    self.newly_held.capacity(),
                )),
        )
    }
}

struct Target<'a> {
    slot: usize,
    source: &'a Source,
    mode: LockMode,
    wait: LockWaitMode,
    bound: bool,
}

impl Target<'_> {
    // Intent locks are per table, row locks are per physical partition.
    // The next pass rechecks existence and keys, so no full heap decode
    // is needed just to lock a projected row.
    fn bind(&mut self, db: &Database, txn: TxnView) -> Result<(), QueryError> {
        if self.bound {
            return Ok(());
        }
        db.bind_locking_read(
            txn,
            &self.source.table,
            self.mode,
            self.wait == LockWaitMode::NoWait,
        )?;
        self.bound = true;
        Ok(())
    }

    fn origin(&self, tokens: &[Value]) -> Result<Option<DmlRowRef>, QueryError> {
        self.source.origin(&tokens[self.slot])
    }
}

pub(super) struct Pass<'a> {
    db: &'a Database,
    txn: TxnView,
    targets: Vec<Target<'a>>,
    pub(super) changed: bool,
}

impl<'a> Pass<'a> {
    pub(super) fn new(
        db: &'a Database,
        txn: TxnView,
        sources: &'a [Source],
        clauses: &[Option<LockClause>],
    ) -> Self {
        let mut targets: Vec<_> = sources
            .iter()
            .zip(clauses)
            .enumerate()
            .filter_map(|(slot, (source, clause))| {
                let clause = clause.as_ref()?;
                Some(Target {
                    slot,
                    source,
                    mode: match clause.mode {
                        LockClauseMode::ForUpdate => LockMode::Exclusive,
                        LockClauseMode::ForShare => LockMode::Shared,
                    },
                    wait: clause.wait,
                    bound: false,
                })
            })
            .collect();
        // The target index breaks ties for one physical row. Preserve an
        // immediate NOWAIT check, then request X before S so two self-joins
        // cannot both acquire S and wait on each other's upgrade.
        targets.sort_by_key(|t| (t.wait != LockWaitMode::NoWait, t.mode == LockMode::Shared));
        Self {
            db,
            txn,
            targets,
            changed: false,
        }
    }

    // Walk the ordered result once, including past a contended prefix.
    // Only successful combinations count for OFFSET/LIMIT. Defer blocking
    // requests until the page is known, so a skipped pair cannot wait.
    pub(super) fn select_page(
        &mut self,
        locks: &mut JoinedLocks,
        rows: &mut Vec<Vec<Value>>,
        start: usize,
        mut offset: usize,
        limit: Option<usize>,
    ) -> Result<(), QueryError> {
        let mut kept = 0;
        let mut pending = Vec::with_capacity(self.targets.len());
        let id = self.txn.txn_id;
        'row: for index in 0..rows.len() {
            if Some(kept) == limit {
                break;
            }
            crate::engine::cancel::check_cancelled()?;
            pending.clear();
            for target in &mut self.targets {
                if target.wait != LockWaitMode::SkipLocked {
                    continue;
                }
                let Some(row) = target.origin(&rows[index][start..])? else {
                    continue;
                };
                let key = (target.slot, row);
                if locks.skipped.contains(&key) {
                    continue 'row;
                }
                if !locks.held.contains(&key) {
                    target.bind(self.db, self.txn)?;
                    let prior = self.db.txn_holds_row_lock(id, row.storage_id, row.row_id);
                    pending.push((key, target.mode, prior));
                }
            }
            if !pending.is_empty() {
                let attempts = pending.iter().map(|&((_, row), mode, _)| (row, mode));
                if let Some(failed) = self.db.try_lock_join_tuple(id, attempts, offset == 0)? {
                    locks.skip(pending[failed].0)?;
                    continue;
                }
            }
            if offset > 0 {
                offset -= 1;
                continue;
            }
            for &(key, _, prior) in &pending {
                locks.acquired(key, !prior)?;
                self.changed = true;
            }
            rows.swap(kept, index);
            kept += 1;
        }
        rows.truncate(kept);
        Ok(())
    }

    pub(super) fn lock_in_order(
        &mut self,
        locks: &mut JoinedLocks,
        rows: &[Vec<Value>],
        start: usize,
        paged: bool,
    ) -> Result<(), QueryError> {
        // Sort across aliases, not within each alias. Never acquire a free
        // suffix before a blocked prefix (including self joins and UNION).
        let mut pending = BTreeSet::new();
        let mut memory = ScopedCharge::new(0);
        for (i, target) in self.targets.iter().enumerate() {
            if paged && target.wait == LockWaitMode::SkipLocked {
                continue;
            }
            for row in rows {
                if let Some(origin) = target.origin(&row[start..])? {
                    if !locks.held.contains(&(target.slot, origin)) && pending.insert((origin, i)) {
                        // Allow for the partially filled tree nodes.
                        memory.add_force(2 * std::mem::size_of::<Origin>())?;
                    }
                }
            }
        }
        let id = self.txn.txn_id;
        for (row, i) in pending {
            crate::engine::cancel::check_cancelled()?;
            let target = &mut self.targets[i];
            target.bind(self.db, self.txn)?;
            let key = (target.slot, row);
            let prior = paged && self.db.txn_holds_row_lock(id, row.storage_id, row.row_id);
            self.changed = true;
            if target.wait == LockWaitMode::Default {
                self.db
                    .acquire_row_lock_blocking(id, row.storage_id, row.row_id, target.mode)?;
            } else if !self.db.try_row_lock_without_wait(
                id,
                row.storage_id,
                row.row_id,
                target.mode,
            )? {
                if target.wait == LockWaitMode::NoWait {
                    return Err(crate::error::catalog::ER_LOCK_NOWAIT.error(
                        "Statement aborted because lock(s) could not be acquired immediately and NOWAIT is set"));
                }
                locks.skip(key)?;
                continue;
            }
            locks.acquired(key, paged && !prior)?;
        }
        Ok(())
    }

    pub(super) fn release_unused(
        &self,
        locks: &mut JoinedLocks,
        rows: &[Vec<Value>],
        start: usize,
    ) -> Result<(), QueryError> {
        if locks.newly_held.is_empty() {
            return Ok(());
        }
        // A refreshed page may have changed after a wait. A row retained
        // by any selected alias must remain locked.
        for row in rows {
            for target in &self.targets {
                if let Some(origin) = target.origin(&row[start..])? {
                    locks.newly_held.remove(&origin);
                }
            }
        }
        for row in locks.newly_held.drain() {
            self.db
                .release_new_row_lock(self.txn.txn_id, row.storage_id, row.row_id);
        }
        Ok(())
    }
}
