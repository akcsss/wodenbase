//! File workers for dependency graphs. Release each child as soon as its own
//! parents commit, without waiting for unrelated tables in the same layer.
use super::*;
use std::collections::{HashMap, VecDeque};
use std::sync::Condvar;

struct Queue {
    ready: VecDeque<usize>,
    parents: Vec<usize>,
    children: Vec<Vec<usize>>,
    issued: Vec<usize>,
    uncommitted: Vec<usize>,
    remaining: usize,
    stopped: bool,
}

impl Queue {
    fn new(tables: &[Table], counts: Vec<usize>) -> Result<Self> {
        Self::with_deferred(tables, counts, &HashSet::new())
    }

    fn with_deferred(
        tables: &[Table],
        counts: Vec<usize>,
        deferred: &HashSet<usize>,
    ) -> Result<Self> {
        let n = tables.len();
        let mut q = Self {
            ready: VecDeque::new(),
            parents: vec![0; n],
            children: vec![vec![]; n],
            issued: vec![0; n],
            remaining: counts.iter().sum(),
            uncommitted: counts,
            stopped: false,
        };
        let ids: HashMap<_, _> = tables
            .iter()
            .enumerate()
            .map(|(i, t)| (&t.name, i))
            .collect();
        for (i, t) in tables.iter().enumerate() {
            if q.uncommitted[i] == 0 {
                continue;
            }
            for parent in t.parents.iter().filter(|_| !deferred.contains(&i)) {
                let &p = ids.get(parent).context("unknown parent in load graph")?;
                if q.uncommitted[p] > 0 {
                    q.parents[i] += 1;
                    q.children[p].push(i);
                }
            }
            if q.parents[i] == 0 {
                q.ready.push_back(i);
            }
        }
        q.ready
            .make_contiguous()
            .sort_by_key(|&i| Reverse(tables[i].rows));
        ensure!(
            q.remaining == 0 || !q.ready.is_empty(),
            "no ready table in load graph"
        );
        Ok(q)
    }

    // Table ids in a manifest are local to the schema. Rebase ready and
    // dependent ids together. Parent and part counts are not ids.
    fn extend(&mut self, other: Self) {
        let offset = self.issued.len();
        self.ready
            .extend(other.ready.into_iter().map(|i| offset + i));
        self.children
            .extend(other.children.into_iter().map(|mut list| {
                for child in &mut list {
                    *child += offset
                }
                list
            }));
        self.issued.extend(other.issued);
        self.parents.extend(other.parents);
        self.uncommitted.extend(other.uncommitted);
        self.remaining += other.remaining;
    }

    fn claim(&mut self, parts: &[Vec<&Part>]) -> Option<(usize, usize)> {
        let table = self.ready.pop_front()?;
        let pos = self.issued[table];
        self.issued[table] += 1;
        if self.issued[table] < parts[table].len() {
            self.ready.push_back(table);
        }
        Some((table, pos))
    }

    fn commit(&mut self, table: usize) {
        self.uncommitted[table] -= 1;
        self.remaining -= 1;
        if self.uncommitted[table] == 0 {
            for &child in &self.children[table] {
                self.parents[child] -= 1;
                if self.parents[child] == 0 {
                    self.ready.push_front(child);
                }
            }
        }
    }
}

struct Workers {
    q: Mutex<Queue>,
    changed: Condvar,
}

// If a connection fails or a worker unwinds, other workers must not wait
// forever for a commit notification. Never retry a possibly committed part.
struct Running<'a>(&'a Workers);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.q.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
        self.0.changed.notify_all();
    }
}

pub(super) fn run(cfg: &Config, m: &Manifest, parts: &[Vec<&Part>], local: bool) -> Result<()> {
    let q = Queue::new(&m.tables, parts.iter().map(Vec::len).collect())?;
    execute(cfg, parts, q, |conn, _, part| {
        write(conn, cfg, m, part, local)
    })
}

// All cross-schema keys here are deferred. Retained cross-schema foreign
// keys use the ordered restore path. The pool can always serve any ready
// local table regardless of how many databases still have work.
pub(super) fn run_group(cfg: &Config, plans: &[Restore<'_>]) -> Result<()> {
    let mut q = Queue::new(&[], vec![])?;
    let mut work = vec![];
    let mut owner = vec![];
    for p in plans {
        let mut parts = vec![Vec::new(); p.m.tables.len()];
        for part in &p.m.parts {
            if !p.pre.skip.contains(&part.table) {
                parts[part.table].push(part);
            }
        }
        let deferred = p.constraints.iter().map(|(id, _, _)| *id).collect();
        q.extend(Queue::with_deferred(
            &p.m.tables,
            parts.iter().map(Vec::len).collect(),
            &deferred,
        )?);
        owner.extend(std::iter::repeat_n(p, parts.len()));
        work.extend(parts);
    }
    execute(cfg, &work, q, |conn, i, part| {
        let p = owner[i];
        write(conn, p.cfg, p.m, part, p.local)
            .with_context(|| format!("loading database {}", p.m.database))
    })
}

fn execute(
    cfg: &Config,
    parts: &[Vec<&Part>],
    q: Queue,
    consume: impl Fn(&mut Conn, usize, &Part) -> Result<()> + Sync,
) -> Result<()> {
    let n = cfg.threads.min(q.remaining);
    if n == 0 {
        return Ok(());
    }
    eprintln!(
        "load: {} file jobs on {n} dependency-aware workers",
        q.remaining
    );
    let shared = Workers {
        q: Mutex::new(q),
        changed: Condvar::new(),
    };
    parallel_limit(cfg, n, (0..n).collect(), |conn, _| {
        let _worker = Running(&shared);
        loop {
            let mut q = shared.q.lock().unwrap();
            while !q.stopped && q.remaining != 0 && q.ready.is_empty() {
                q = shared.changed.wait(q).unwrap();
            }
            if q.stopped || q.remaining == 0 {
                return Ok(());
            }
            let (i, j) = q.claim(parts).context("empty ready queue")?;
            drop(q);
            let part = parts[i][j];
            consume(conn, i, part).with_context(|| format!("loading {}", part.file.path))?;
            shared.q.lock().unwrap().commit(i);
            shared.changed.notify_all();
        }
    })?;
    ensure!(
        shared.q.into_inner().unwrap().remaining == 0,
        "unfinished foreign key load"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str, parents: &[&str]) -> Table {
        Table {
            json_paths: Default::default(),
            json_checksum: None,
            source_name: None,
            name: name.into(),
            ddl: Artifact {
                path: String::new(),
                blake3: String::new(),
                inline: None,
            },
            columns: vec![],
            generated: vec![],
            split_key: None,
            parents: parents.iter().map(|p| p.to_string()).collect(),
            rows: 1,
            indexes: vec![],
        }
    }

    #[test]
    fn releases_only_after_all_parent_parts_commit() -> Result<()> {
        let t = [
            table("slow", &[]),
            table("fast", &[]),
            table("next", &["fast"]),
            table("last", &["slow", "next"]),
        ];
        let mut q = Queue::new(&t, vec![2, 1, 1, 1])?;
        assert_eq!(q.ready, [0, 1]);
        q.commit(1);
        assert_eq!(q.ready.front(), Some(&2));
        q.commit(2);
        q.commit(0);
        assert!(!q.ready.contains(&3));
        q.commit(0);
        assert_eq!(q.ready.front(), Some(&3));
        assert_eq!(q.remaining, 1);
        Ok(())
    }

    #[test]
    fn grouped_ids_do_not_cross_schemas() -> Result<()> {
        let tables = [table("p", &[]), table("child", &["p"])];
        let mut q = Queue::new(&tables, vec![2, 1])?;
        q.extend(Queue::new(&tables, vec![1, 2])?);
        assert_eq!(q.ready, [0, 2]);
        assert_eq!(q.remaining, 6);
        q.commit(2);
        assert!(q.ready.contains(&3) && !q.ready.contains(&1));
        q.commit(0);
        q.commit(0);
        assert!(q.ready.contains(&1));
        Ok(())
    }

    #[test]
    fn empty_parent_and_abort_wake_waiters() -> Result<()> {
        let t = [table("empty", &[]), table("dependent", &["empty"])];
        let q = Queue::new(&t, vec![0, 1])?;
        assert_eq!(q.ready, [1]);
        let workers = Workers {
            q: Mutex::new(q),
            changed: Condvar::new(),
        };
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let q = workers.q.lock().unwrap();
                let (q, _) = workers
                    .changed
                    .wait_timeout_while(q, std::time::Duration::from_secs(2), |q| !q.stopped)
                    .unwrap();
                assert!(q.stopped);
            });
            drop(Running(&workers));
            waiter.join().unwrap();
        });
        Ok(())
    }
}
