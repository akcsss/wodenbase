use super::*;
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{self, BufWriter, Write};

#[derive(Default, Serialize, serde::Deserialize)]
pub(super) struct Summary {
    pub tables: u64,
    pub source_rows: u64,
    pub target_rows: u64,
    pub ranges: usize,
    pub dirty_ranges: usize,
    pub missing: u64,
    pub extra: u64,
    pub modified: u64,
    pub fields: u64,
    pub issues: u64,
    pub reported: u64,
    pub truncated: bool,
}
impl Summary {
    pub fn different(&self) -> bool {
        self.missing != 0 || self.extra != 0 || self.modified != 0 || self.issues != 0
    }
}

pub(super) struct Report<'a> {
    cfg: &'a Config,
    writer: Option<BufWriter<Box<dyn Write>>>,
    pub summary: Summary,
    pub capture: Option<repair::Catalog>,
    pub current: Option<Value>,
}
impl<'a> Report<'a> {
    pub fn new(cfg: &'a Config) -> Self {
        Self {
            cfg,
            writer: None,
            summary: Summary::default(),
            capture: None,
            current: None,
        }
    }
    fn writer(&mut self) -> Result<&mut BufWriter<Box<dyn Write>>> {
        if self.writer.is_none() {
            let out: Box<dyn Write> = if let Some(path) = &self.cfg.output {
                let mut opts = std::fs::OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                Box::new(
                    opts.open(path)
                        .with_context(|| format!("creating {}", path.display()))?,
                )
            } else {
                Box::new(io::stdout())
            };
            let mut w = BufWriter::new(out);
            w.write_all(b"{\"differences\":[")?;
            self.writer = Some(w);
        }
        Ok(self.writer.as_mut().unwrap())
    }
    pub fn event(&mut self, make: impl FnOnce() -> Result<Value>) -> Result<()> {
        if self
            .cfg
            .max_diffs
            .is_some_and(|limit| self.summary.reported >= limit)
        {
            self.summary.truncated = true;
            return Ok(());
        }
        if matches!(self.cfg.command, config::Command::Repair) {
            if let Some(catalog) = &mut self.capture {
                catalog.push(make()?)?;
            } else {
                self.current = Some(make()?);
            }
            self.summary.reported += 1;
            return Ok(());
        }
        let separator = self.summary.reported > 0;
        let w = self.writer()?;
        if separator {
            w.write_all(b",")?;
        }
        serde_json::to_writer(w, &make()?)?;
        self.summary.reported += 1;
        Ok(())
    }
    pub fn issue(&mut self, db: &str, table: &str, kind: &str) -> Result<()> {
        self.summary.issues += 1;
        self.event(|| Ok(json!({"database":db,"table":table,"kind":kind})))
    }
    pub fn scanned(&mut self, src: u64, dst: u64, count: usize) -> Result<()> {
        self.summary.tables += 1;
        self.summary.source_rows = self
            .summary
            .source_rows
            .checked_add(src)
            .context("source count overflow")?;
        self.summary.target_rows = self
            .summary
            .target_rows
            .checked_add(dst)
            .context("target count overflow")?;
        self.summary.ranges += count;
        Ok(())
    }
    pub fn finish(mut self) -> Result<Summary> {
        if matches!(self.cfg.command, config::Command::Diff)
            || self.cfg.output.is_some()
            || self.summary.different()
        {
            let summary = serde_json::to_vec(&self.summary)?;
            let w = self.writer()?;
            w.write_all(b"],\"summary\":")?;
            w.write_all(&summary)?;
            w.write_all(b"}\n")?;
            w.flush()?;
        }
        Ok(self.summary)
    }
}
