//! Offline MySQL -> Wodenbase transfer. Only metadata survives a table
//! transfer. The target pulls blocks from a live MySQL result set.
use super::*;
use mysql::LocalInfileHandler;
use schema::Table;
use std::{
    collections::{BTreeMap, HashSet},
    io,
    sync::mpsc,
};
use storage::Manifest;

pub fn plan(configs: &[Config]) -> Result<Vec<Manifest>> {
    let mut c = configs[0]
        .source
        .as_ref()
        .context("missing copy source")?
        .connect()
        .context("connecting to MySQL source")?;
    let version = c
        .query_first::<String, _>("SELECT VERSION()")?
        .context("missing source version")?;
    ensure!(
        !version.to_ascii_lowercase().contains("wodenbase"),
        "copy requires a MySQL source"
    );
    let mut group = Vec::new();
    let mut seen = HashSet::new();
    for target in configs {
        let mut cfg = target
            .source
            .as_deref()
            .context("missing copy source")?
            .clone();
        c.query_drop(format!("USE {}", ident(&cfg.database)))?;
        cfg.database = c
            .query_first("SELECT DATABASE()")?
            .context("missing database")?;
        ensure!(
            seen.insert(cfg.database.clone()),
            "duplicate source database {}",
            cfg.database
        );
        let (mut m, estimates) = dump::metadata(&mut c, &cfg)?;
        // Only scheduling and index build decisions use statistics. The
        // verifier compares the exact counts and digests from the stream.
        for (table, estimate) in m.tables.iter_mut().zip(estimates) {
            table.rows = estimate;
        }
        // With no prior dump we must discover row SRIDs before target DDL.
        let mut observed = BTreeMap::new();
        for (i, table) in m.tables.iter().enumerate() {
            for col in table.read_columns().filter(|col| col.spatial()) {
                let name = ident(&col.name);
                let ids: Vec<u32> = c.query(format!(
                    "SELECT DISTINCT ST_SRID({name}) FROM {} WHERE {name} IS NOT NULL",
                    ident(&table.name)
                ))?;
                ensure!(
                    c.warnings() == 0,
                    "warnings reading SRIDs for {}",
                    table.name
                );
                observed
                    .entry(i)
                    .or_insert_with(spatial::Ids::new)
                    .extend(ids);
            }
        }
        m.spatial = spatial::capture(&mut c, &m, &cfg, observed)?;
        eprintln!(
            "copy: {} ({} tables), {} workers",
            cfg.database,
            m.tables.len(),
            cfg.threads
        );
        group.push(m);
    }
    Ok(group)
}

fn can_stream(t: &Table) -> bool {
    !t.columns.is_empty()
        && t.json_paths.is_empty()
        && !t.has_domains()
        && !t.columns.iter().any(|col| col.spatial() || col.hex_input())
}

// Reserve extra source connections for the largest splittable tables.
// Each active table already has one reader. The sum of floored shares
// cannot exceed the budget, leaving at least one active table worker.
pub fn schedule(
    m: &Manifest,
    group: Vec<usize>,
    threads: usize,
    local: bool,
) -> (usize, Vec<(usize, usize)>) {
    let total = group
        .iter()
        .map(|&i| u128::from(m.tables[i].rows))
        .sum::<u128>()
        .max(1);
    let mut workers = threads;
    let jobs = group
        .into_iter()
        .map(|i| {
            let t = &m.tables[i];
            let share = (u128::from(t.rows) * threads as u128 / total) as usize;
            let readers = if local && can_stream(t) && t.split_key.is_some() && t.rows >= 250_000 {
                share.max(1)
            } else {
                1
            };
            workers -= readers - 1;
            (i, readers)
        })
        .collect();
    (workers, jobs)
}

pub fn table(
    target: &mut Conn,
    cfg: &Config,
    m: &Manifest,
    t: &Table,
    local: bool,
    readers: usize,
) -> Result<(u64, u128)> {
    let mut source = cfg.connect()?;
    let mut original = t.clone();
    original.name = t.file_name().to_owned();
    let query = original.select(m.source_database.as_deref().unwrap_or(&m.database));
    let contents = if local && can_stream(t) {
        let mut cfg = cfg.clone();
        cfg.threads = readers;
        let filters = if readers > 1 {
            dump::filters(&mut source, &cfg, &original)?
        } else {
            vec![]
        };
        let degree = readers.clamp(2, 16);
        let sql = load::infile_sql(t, Some(degree), false);
        // Release the planning connection before starting range workers.
        let single = (filters.len() <= 1).then_some(source);
        if single.is_none() {
            eprintln!(
                "streaming {}.{}: {} ranges, up to {readers} readers",
                m.database,
                t.name,
                filters.len()
            );
        }
        // The driver owns a 'static callback. Send the final count and
        // digest only after EOF and after checking source diagnostics.
        let (tx, rx) = mpsc::sync_channel(1);
        let mut once = Some((tx, single, filters));
        target.set_local_infile_handler(Some(LocalInfileHandler::new(move |requested, out| {
            if requested != b"wr-part" {
                return Err(io::Error::other("unexpected LOCAL file"));
            }
            let (tx, single, filters) = once
                .take()
                .ok_or_else(|| io::Error::other("repeated LOCAL request"))?;
            let send = |block: &[u8]| out.send_block(block);
            let result = if let Some(mut source) = single {
                stream(&mut source, &original, &query, send)
            } else {
                parallel_stream(&cfg, &original, &query, filters, send)
            }
            .map_err(io::Error::other)?;
            tx.send(result).map_err(io::Error::other)
        })));
        let result = checked(target, &sql);
        target.set_local_infile_handler(None);
        let loaded = result?;
        let contents = rx
            .try_recv()
            .context("target did not consume the complete stream")?;
        ensure!(
            loaded == contents.0,
            "read {} rows, committed {loaded}",
            contents.0
        );
        contents
    } else {
        target.query_drop("START TRANSACTION")?;
        match data::insert_stream(target, t, &mut source, &query) {
            Ok(contents) => {
                target
                    .query_drop("COMMIT")
                    .context("commit outcome unknown")?;
                contents
            }
            Err(err) => {
                let _ = target.query_drop("ROLLBACK");
                return Err(err);
            }
        }
    };
    eprintln!("committed {}.{} ({} rows)", m.database, t.name, contents.0);
    Ok(contents)
}

// The channel contains only row-aligned blocks. Dropping the receiver
// on a send error unblocks every producer before the scope joins. A
// source error must escape the callback before the driver sends EOF.
fn parallel_stream(
    cfg: &Config,
    t: &Table,
    query: &str,
    filters: Vec<String>,
    mut send: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<(u64, u128)> {
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(cfg.threads);
        let producers = scope.spawn(move || {
            parallel(cfg, filters, |c, filter| {
                stream(c, t, &format!("{query}{filter}"), |block| {
                    tx.send(block.to_vec())
                        .map_err(|_| io::Error::other("LOAD stopped"))
                })
            })
        });
        for block in rx {
            send(&block)?;
        }
        let results = producers
            .join()
            .map_err(|_| anyhow::anyhow!("copy reader panicked"))??;
        let (mut rows, mut digest) = (0u64, 0u128);
        for (count, hash) in results {
            rows = rows.checked_add(count).context("row count overflow")?;
            digest = digest.wrapping_add(hash);
        }
        Ok((rows, digest))
    })
}

fn stream(
    source: &mut Conn,
    t: &Table,
    query: &str,
    mut send: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<(u64, u128)> {
    const BLOCK: usize = 256 * 1024;
    let mut decoder = data::Decoder::new(t);
    let mut writer = data::Writer::Local(Vec::with_capacity(BLOCK + 4096));
    let mut result = source.query_iter(query)?;
    let mut rows = 0;
    let mut digest = 0u128;
    while let Some(row) =
        result.next_text_packet(|packet| decoder.consume(packet, t, Some(&mut writer)))
    {
        digest = digest.wrapping_add(row??);
        rows += 1;
        if let data::Writer::Local(block) = &mut writer {
            if block.len() >= BLOCK {
                send(block)?;
                block.clear();
            }
        }
    }
    drop(result);
    ensure!(source.warnings() == 0, "warnings while reading {}", t.name);
    if let data::Writer::Local(block) = writer {
        if !block.is_empty() {
            send(&block)?;
        }
    }
    Ok((rows, digest))
}
