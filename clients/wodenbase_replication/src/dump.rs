use super::*;
use schema::Table;
use std::fs;
use storage::{Artifact, Manifest, Part};

struct Job {
    table: usize,
    range: usize,
    filter: String,
}

fn jobs(
    c: &mut Conn,
    cfg: &Config,
    id: usize,
    t: &Table,
    table_count: usize,
    estimate: u64,
) -> Result<Vec<Job>> {
    let single = || {
        vec![Job {
            table: id,
            range: 0,
            filter: String::new(),
        }]
    };
    let Some(key) = &t.split_key else {
        return Ok(single());
    };
    if cfg.threads == 1 {
        return Ok(single());
    }
    let k = ident(key);
    let query = format!("SELECT MIN({k}),MAX({k}) FROM {}", ident(&t.name));
    let (Some(lo), Some(hi)) = c
        .query_first::<(Option<String>, Option<String>), _>(query)?
        .context("missing bounds")?
    else {
        return Ok(single());
    };
    let (lo, hi) = (lo.parse::<i128>()?, hi.parse::<i128>()?);
    let span = hi - lo + 1;
    // A last wave with only a few tables leaves most connections idle.
    // Split sizeable ranges into enough jobs to rebalance those stragglers.
    let target = if span >= 65_536 && !table_count.is_multiple_of(cfg.threads) {
        let pieces = if table_count < cfg.threads {
            cfg.threads.div_ceil(table_count)
        } else {
            (cfg.threads * 3).div_ceil(table_count)
        } as i128;
        (cfg.chunk_rows as i128).min(((span - 1) / pieces + 1).max(32768))
    } else {
        cfg.chunk_rows as i128
    };
    let composite = t
        .indexes
        .iter()
        .any(|(idx, seq, _, _)| idx == "PRIMARY" && *seq > 1);
    let width = if composite {
        // A narrow composite prefix may still represent a large table.
        // Balance available worker slots without fragmenting tiny tables.
        let share = cfg.threads.div_ceil(table_count);
        let chunk = if estimate >= 65_536 && share > 1 {
            cfg.chunk_rows
                .min(estimate.div_ceil(share as u64).max(32768) as usize)
        } else {
            cfg.chunk_rows
        };
        prefix_width(span, estimate, chunk, cfg.threads)
    } else {
        target.max((span - 1) / (cfg.threads as i128 * 16) + 1)
    };
    if span <= width {
        return Ok(single());
    }
    Ok((lo..=hi)
        .step_by(width.min(usize::MAX as i128) as usize)
        .enumerate()
        .map(|(range, a)| {
            let filter = if a + width > hi {
                format!(" WHERE {k}>={a}")
            } else {
                format!(" WHERE {k}>={a} AND {k}<{}", a + width)
            };
            Job {
                table: id,
                range,
                filter,
            }
        })
        .collect())
}

// Direct readers share the dump planner's disjoint integer ranges but
// send complete rows to the target writer instead of publishing parts.
pub(crate) fn filters(c: &mut Conn, cfg: &Config, t: &Table) -> Result<Vec<String>> {
    c.query_drop(format!("USE {}", ident(&cfg.database)))?;
    Ok(jobs(c, cfg, 0, t, 1, t.rows)?
        .into_iter()
        .map(|job| job.filter)
        .collect())
}

// A dense composite key can have millions of rows in a few thousand
// leading values. Statistics only size tasks. MIN/MAX define coverage.
fn prefix_width(span: i128, estimate: u64, chunk: usize, threads: usize) -> i128 {
    let wanted = if estimate == 0 {
        threads as u64
    } else {
        estimate.div_ceil(chunk as u64)
    };
    let jobs = wanted.clamp(1, threads as u64 * 16) as i128;
    (span - 1) / jobs + 1
}

#[test]
fn composite_ranges_cover_sparse_dense_and_unsigned_keys() {
    assert_eq!(prefix_width(10, 1_000_000, 250_000, 8), 3);
    assert_eq!(prefix_width(1, 4_000_000, 250_000, 8), 1);
    assert_eq!(prefix_width(1800, 100_000_000, 250_000, 8), 15);
    assert_eq!(prefix_width(1i128 << 64, 0, 1, 8), 1i128 << 61);
    assert_eq!(prefix_width(1000, 3, 10, 8), 1000);
}

// Visit consecutive ranges from different tables before returning to the
// same file. Keep a bounded set of active tables for InnoDB read-ahead.
fn interleave(work: &mut [Job], threads: usize) {
    if threads < 2 {
        return;
    }
    let active = threads.saturating_mul(2);
    work.sort_unstable_by_key(|j| (j.table / active, j.range, j.table));
}

fn stream(
    c: &mut Conn,
    cfg: &Config,
    t: &Table,
    job: Job,
    unicode_source: bool,
) -> Result<(Vec<Part>, spatial::Ids)> {
    let mut out = vec![];
    let mut result = c.query_iter(format!("{}{}", t.select(&cfg.database), job.filter))?;
    let ext = format!("{:?}", cfg.format).to_lowercase();
    let mut decoder = data::Decoder::new(t);
    decoder.unicode_source = unicode_source;
    let mut writer = None;
    let (mut rows, mut digest) = (0, 0u128);
    while let Some(r) = result.next_text_packet(|packet| -> Result<_> {
        if writer.is_none() {
            let path = format!(
                "data/{}/{:06}/part-{:06}-{:06}.{ext}",
                hex::encode(&cfg.database),
                job.table,
                job.range,
                out.len()
            );
            writer = Some(data::Writer::new(cfg, t, path)?);
        }
        decoder.consume(packet, t, writer.as_mut())
    }) {
        digest = digest.wrapping_add(r?.inspect_err(|_| result.abort())?);
        rows += 1;
        if rows == cfg.chunk_rows as u64 {
            out.push(Part {
                table: job.table,
                file: writer
                    .take()
                    .unwrap()
                    .finish()
                    .inspect_err(|_| result.abort())?,
                rows,
                digest,
                quoted: std::mem::take(&mut decoder.quoted),
                text_aliases: std::mem::take(&mut decoder.text_aliases),
            });
            rows = 0;
            digest = 0;
        }
    }
    if let Some(writer) = writer {
        out.push(Part {
            table: job.table,
            file: writer.finish()?,
            rows,
            digest,
            quoted: decoder.quoted,
            text_aliases: decoder.text_aliases,
        })
    }
    drop(result);
    ensure!(c.warnings() == 0, "warnings while reading {}", t.name);
    Ok((out, decoder.srids))
}

pub fn run(configs: &[Config]) -> Result<u64> {
    let mut paths = Vec::<std::path::PathBuf>::new();
    for cfg in configs {
        fs::create_dir_all(&cfg.dir)?;
        let dir = cfg.dir.canonicalize()?;
        ensure!(
            paths
                .iter()
                .all(|p| !p.starts_with(&dir) && !dir.starts_with(p)),
            "duplicate or nested dump directory"
        );
        ensure!(
            fs::read_dir(&dir)?.next().is_none(),
            "dump requires an empty directory"
        );
        paths.push(dir);
    }
    // One connection budget for all databases. Build all plans first and
    // publish manifests only after the last worker has completed.
    let first = &configs[0];
    let mut c = first.connect()?;
    let unicode_source = c
        .query_first::<String, _>("SELECT VERSION()")?
        .is_some_and(|v| v.to_ascii_lowercase().contains("wodenbase"));
    let mut manifests = Vec::with_capacity(configs.len());
    let mut work = vec![];
    let mut resolved = std::collections::HashSet::new();
    for (db, cfg) in configs.iter().enumerate() {
        c.query_drop(format!("USE {}", ident(&cfg.database)))?;
        let mut cfg = cfg.clone();
        cfg.database = c
            .query_first::<String, _>("SELECT DATABASE()")?
            .context("missing source database")?;
        ensure!(
            resolved.insert(cfg.database.clone()),
            "duplicate resolved database: {}",
            cfg.database
        );
        let (m, queue) = plan(&mut c, &cfg)?;
        work.extend(queue.into_iter().enumerate().map(|(n, j)| (n, db, j)));
        manifests.push(m);
    }
    if configs.len() > 1 {
        work.sort_unstable_by_key(|(n, db, _)| (*n, *db));
    }
    let results = parallel(first, work, |c, (_, db, job)| {
        let cfg = &configs[db];
        let table = &manifests[db].tables[job.table];
        let index = job.table;
        let (parts, ids) = stream(c, cfg, table, job, unicode_source)
            .with_context(|| format!("reading {}.{}", cfg.database, table.name))?;
        Ok((db, index, parts, ids))
    })?;
    let mut total = 0u64;
    let mut observed = vec![std::collections::BTreeMap::new(); configs.len()];
    for (db, index, parts, ids) in results {
        if !ids.is_empty() {
            observed[db]
                .entry(index)
                .or_insert_with(spatial::Ids::new)
                .extend(ids);
        }
        let m = &mut manifests[db];
        for part in parts {
            total = total.checked_add(part.rows).context("row count overflow")?;
            m.tables[part.table].rows += part.rows;
            m.parts.push(part);
        }
    }
    for ((m, cfg), ids) in manifests.iter_mut().zip(configs).zip(observed) {
        m.spatial = spatial::capture(&mut c, m, cfg, ids)?;
        m.parts.sort_by(|a, b| a.file.path.cmp(&b.file.path));
        m.text_checksum = schema::text_checksum(&m.tables, &m.parts)?;
    }
    for (m, cfg) in manifests.iter().zip(configs) {
        m.publish(&cfg.dir)?;
    }
    Ok(total)
}

fn plan(c: &mut Conn, cfg: &Config) -> Result<(Manifest, Vec<Job>)> {
    let (m, estimates) = metadata(c, cfg)?;
    let mut work = vec![];
    for (i, (t, estimate)) in m.tables.iter().zip(estimates).enumerate() {
        work.extend(jobs(c, cfg, i, t, m.tables.len(), estimate)?)
    }
    interleave(&mut work, cfg.threads);
    eprintln!(
        "dump: {} tables, {} jobs, {} workers",
        m.tables.len(),
        work.len(),
        cfg.threads
    );
    Ok((m, work))
}

pub(crate) fn metadata(c: &mut Conn, cfg: &Config) -> Result<(Manifest, Vec<u64>)> {
    let ddl: String = schema::show(c, "DATABASE", &cfg.database)?
        .get(1)
        .context("missing database definition")?;
    let create_db = Artifact::sql(cfg, "schema/database.sql".into(), &ddl)?;
    let tables = schema::tables(c, cfg)?;
    let objects = schema::objects(c, cfg)?;
    creation::check_manifest(&objects)?;
    let (views, programs) = views::capture(c, &cfg.database, &objects)?;
    let auth = auth::export(c, cfg)?;
    let estimates: std::collections::HashMap<String, Option<u64>> = c
        .query::<(String, Option<u64>), _>(format!(
            "SELECT TABLE_NAME, TABLE_ROWS FROM information_schema.tables WHERE TABLE_SCHEMA={}",
            lit(&cfg.database)
        ))?
        .into_iter()
        .collect();
    let rows = tables
        .iter()
        .map(|t| estimates.get(&t.name).copied().flatten().unwrap_or(0))
        .collect();
    Ok((
        Manifest {
            target: Default::default(),
            folded_source: match c
                .query_first::<String, _>("SELECT @@lower_case_table_names")?
                .as_deref()
            {
                Some("1") => true,
                // Mode 2 preserves spelling but resolves names without case.
                // All direct dependencies come from the same live server.
                Some("2") => matches!(cfg.command, config::Command::Copy),
                _ => false,
            },
            source_database: None,
            version: storage::MANIFEST_VERSION,
            database: cfg.database.clone(),
            format: cfg.format,
            json_mode: cfg.json_mode.unwrap_or_default(),
            create_db,
            text_checksum: None,
            spatial: Default::default(),
            tables,
            objects,
            program_checksum: views::program_checksum(&programs)?,
            programs,
            view_checksum: views::checksum(&views)?,
            views,
            auth,
            parts: vec![],
        },
        rows,
    ))
}

#[test]
fn ranges_rotate_with_bounded_table_fanout() {
    let mut jobs: Vec<_> = (0..5)
        .flat_map(|table| {
            (0..2).map(move |range| Job {
                table,
                range,
                filter: String::new(),
            })
        })
        .collect();
    interleave(&mut jobs, 2);
    assert_eq!(
        jobs.iter().map(|j| j.table).collect::<Vec<_>>(),
        [0, 1, 2, 3, 0, 1, 2, 3, 4, 4]
    );
    for table in 0..5 {
        assert_eq!(
            jobs.iter()
                .filter(|j| j.table == table)
                .map(|j| j.range)
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }
}
