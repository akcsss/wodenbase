//! Stream bounded, row-aligned blocks through successive LOCAL statements.
//! Only the target writer chooses commit boundaries, including when readers
//! interleave disjoint ranges. A closed channel is never a successful EOF.
use super::*;
use mysql::LocalInfileHandler;
use std::{
    io,
    sync::mpsc::{self, Receiver, SyncSender},
};

type Contents = (u64, u128);

pub(super) struct Source<'a> {
    pub conn: Conn,
    pub cfg: &'a Config,
    pub table: &'a Table,
    pub query: &'a str,
    pub filters: Vec<String>,
}

#[derive(Default)]
struct Block {
    data: Vec<u8>,
    // End of encoded line and original row size before escaping.
    rows: Vec<(usize, u64)>,
}

enum Message {
    Rows(Block),
    End(Result<Contents>),
}

fn stream(source: &mut Conn, t: &Table, query: &str, tx: &SyncSender<Message>) -> Result<Contents> {
    const BLOCK: usize = 256 * 1024;
    let mut decoder = data::Decoder::new(t);
    let mut writer = data::Writer::Local(Vec::new());
    let mut ends = Vec::new();
    let mut result = source.query_iter(query)?;
    let mut rows = 0;
    let mut digest = 0u128;
    while let Some(row) = result.next_text_packet(|packet| {
        decoder
            .consume(packet, t, Some(&mut writer))
            .map(|hash| (hash, packet.len() as u64))
    }) {
        let (hash, size) = row?.inspect_err(|_| result.abort())?;
        digest = digest.wrapping_add(hash);
        rows += 1;
        let data::Writer::Local(data) = &mut writer else {
            unreachable!()
        };
        ends.push((data.len(), size));
        if data.len() >= BLOCK || ends.len() >= 16_384 {
            let block = Block {
                data: std::mem::take(data),
                rows: std::mem::take(&mut ends),
            };
            if tx.send(Message::Rows(block)).is_err() {
                result.abort();
                bail!("LOAD stopped");
            }
        }
    }
    drop(result);
    ensure!(source.warnings() == 0, "warnings while reading {}", t.name);
    if !ends.is_empty() {
        let data::Writer::Local(data) = writer else {
            unreachable!()
        };
        tx.send(Message::Rows(Block { data, rows: ends }))
            .map_err(|_| anyhow::anyhow!("LOAD stopped"))?;
    }
    Ok((rows, digest))
}

impl Source<'_> {
    fn read(self, tx: &SyncSender<Message>) -> Result<Contents> {
        let Self {
            mut conn,
            cfg,
            table,
            query,
            filters,
        } = self;
        if filters.len() <= 1 {
            return stream(&mut conn, table, query, tx);
        }
        drop(conn);
        let parts = parallel(cfg, filters, |c, filter| {
            stream(c, table, &format!("{query}{filter}"), tx)
                .with_context(|| format!("reading {}.{}{}", cfg.database, table.name, filter))
        })?;
        let (mut rows, mut digest) = (0u64, 0u128);
        for (count, hash) in parts {
            rows = rows.checked_add(count).context("row count overflow")?;
            digest = digest.wrapping_add(hash);
        }
        Ok((rows, digest))
    }
}

struct Feed {
    rx: Receiver<Message>,
    block: Block,
    pos: usize,
    end: Option<Contents>,
}

impl Feed {
    fn ready(&mut self) -> Result<bool> {
        if self.pos < self.block.rows.len() {
            return Ok(true);
        }
        if self.end.is_some() {
            return Ok(false);
        }
        match self
            .rx
            .recv()
            .context("source closed before LOAD completed")?
        {
            Message::Rows(block) => {
                self.block = block;
                self.pos = 0;
                Ok(true)
            }
            Message::End(result) => {
                self.end = Some(result?);
                Ok(false)
            }
        }
    }

    fn send_batch(
        &mut self,
        limits: Limits,
        mut send: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<Batch> {
        let mut batch = Batch::default();
        while !batch.full(limits) && self.ready()? {
            let start = self.pos;
            while let Some(&(_, size)) = self.block.rows.get(self.pos) {
                if !batch.push(limits, size) {
                    break;
                }
                self.pos += 1;
            }
            if self.pos > start {
                let offset = if start == 0 {
                    0
                } else {
                    self.block.rows[start - 1].0
                };
                let end = self.block.rows[self.pos - 1].0;
                send(&self.block.data[offset..end])?;
            }
            if self.pos < self.block.rows.len() {
                break;
            }
        }
        Ok(batch)
    }
}

fn upload(
    target: &mut Conn,
    sql: &str,
    progress: &mut Progress<'_>,
    rx: Receiver<Message>,
) -> Result<Contents> {
    let limits = progress.limits;
    let mut feed = Feed {
        rx,
        block: Block::default(),
        pos: 0,
        end: None,
    };
    while feed.ready()? {
        // The callback must own its state ('static). Return the unconsumed
        // suffix to the next statement only after a successful upload.
        let (tx, returned) = mpsc::sync_channel(1);
        let mut once = Some(feed);
        target.set_local_infile_handler(Some(LocalInfileHandler::new(move |requested, out| {
            if requested != b"wr-part" {
                return Err(io::Error::other("unexpected LOCAL file"));
            }
            let mut input = once
                .take()
                .ok_or_else(|| io::Error::other("repeated LOCAL request"))?;
            let batch = input
                .send_batch(limits, |block| out.send_block(block))
                .map_err(io::Error::other)?;
            tx.send((input, batch))
                .map_err(|_| io::Error::other("LOAD stopped"))
        })));
        let result = checked(target, sql);
        target.set_local_infile_handler(None);
        let loaded = result.context("autocommit LOAD failed; check the last batch before retry")?;
        let (input, batch) = returned.try_recv().context("incomplete LOCAL upload")?;
        ensure!(
            loaded == batch.rows,
            "sent {} rows, LOAD reported {loaded}",
            batch.rows
        );
        progress.committed(batch);
        feed = input;
    }
    feed.end.context("missing source totals")
}

pub(super) fn transfer(
    target: &mut Conn,
    sql: &str,
    progress: &mut Progress<'_>,
    failed: &AtomicBool,
    source: Source<'_>,
) -> Result<Contents> {
    if source.filters.len() > 1 {
        eprintln!(
            "streaming {}: {} ranges, up to {} readers",
            progress.table,
            source.filters.len(),
            source.cfg.threads
        );
    }
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(source.cfg.threads);
        let reader = scope.spawn(move || {
            let result = source.read(&tx);
            let _ = tx.send(Message::End(result));
        });
        // Drop the receiver before joining, including on a target error.
        let result = upload(target, sql, progress, rx);
        if let Err(err) = &result {
            failed.store(true, Ordering::Release);
            if !reader.is_finished() {
                eprintln!("{} LOAD failed while readers stop: {err:#}", progress.table);
            }
        }
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("copy reader panicked"))?;
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(messages: Vec<Message>) -> Feed {
        let (tx, rx) = mpsc::sync_channel(messages.len());
        for msg in messages {
            tx.send(msg).unwrap();
        }
        Feed {
            rx,
            block: Block::default(),
            pos: 0,
            end: None,
        }
    }

    #[test]
    fn boundaries_span_blocks_and_preserve_escaped_rows() -> Result<()> {
        for (limits, expected) in [
            (Limits { rows: 0, bytes: 0 }, vec![4]),
            (Limits { rows: 3, bytes: 0 }, vec![3, 1]),
            (Limits { rows: 0, bytes: 7 }, vec![2, 1, 1]),
            (Limits { rows: 2, bytes: 20 }, vec![2, 2]),
            (Limits { rows: 3, bytes: 6 }, vec![1, 1, 1, 1]),
        ] {
            let mut input = feed(vec![
                Message::Rows(Block {
                    data: b"a\n".to_vec(),
                    rows: vec![(2, 2)],
                }),
                Message::Rows(Block {
                    data: b"x\\,y\noversized\nz\n".to_vec(),
                    rows: vec![(5, 5), (15, 10), (17, 2)],
                }),
                Message::End(Ok((4, 123))),
            ]);
            let mut output = Vec::new();
            let mut sizes = Vec::new();
            while input.ready()? {
                let batch = input.send_batch(limits, |slice| {
                    output.extend_from_slice(slice);
                    Ok(())
                })?;
                sizes.push(batch.rows);
            }
            assert_eq!(sizes, expected);
            assert_eq!(output, b"a\nx\\,y\noversized\nz\n");
            assert_eq!(input.end, Some((4, 123)));
        }
        Ok(())
    }

    #[test]
    fn partial_last_batch_requires_successful_source_eof() {
        for error in [
            None,
            Some(Message::End(Err(anyhow::anyhow!("read failed")))),
        ] {
            let mut msgs = vec![Message::Rows(Block {
                data: b"a\nb\nc\n".to_vec(),
                rows: vec![(2, 2), (4, 2), (6, 2)],
            })];
            msgs.extend(error);
            let mut input = feed(msgs);
            let limits = Limits { rows: 2, bytes: 0 };
            assert_eq!(input.send_batch(limits, |_| Ok(())).unwrap().rows, 2);
            assert!(input.send_batch(limits, |_| Ok(())).is_err());
        }
    }
}
