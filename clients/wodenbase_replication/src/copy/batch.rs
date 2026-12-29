//! Transaction boundaries use source text-protocol row bytes, before either
//! SQL quoting or LOCAL escaping. Keep the counters independent of transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub rows: u64,
    pub bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            rows: 1_000_000,
            bytes: 256 * 1024 * 1024,
        }
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Batch {
    pub rows: u64,
    pub bytes: u64,
}

impl Batch {
    pub fn full(&self, limits: Limits) -> bool {
        (limits.rows != 0 && self.rows >= limits.rows)
            || (limits.bytes != 0 && self.bytes >= limits.bytes)
    }

    // A row larger than the byte budget is admitted alone, never split.
    pub fn push(&mut self, limits: Limits, size: u64) -> bool {
        if self.full(limits)
            || (self.rows != 0
                && limits.bytes != 0
                && size > limits.bytes.saturating_sub(self.bytes))
        {
            return false;
        }
        self.rows += 1;
        self.bytes = self.bytes.saturating_add(size);
        true
    }
}

pub struct Progress<'a> {
    pub limits: Limits,
    pub table: &'a str,
    pub rows: u64,
    pub batches: u64,
}

impl<'a> Progress<'a> {
    pub fn new(table: &'a str, limits: Limits) -> Self {
        Self {
            limits,
            table,
            rows: 0,
            batches: 0,
        }
    }

    pub fn committed(&mut self, batch: Batch) {
        self.batches += 1;
        self.rows += batch.rows;
        eprintln!(
            "batch committed {} batch={} rows={} bytes={} total_rows={}",
            self.table, self.batches, batch.rows, batch.bytes, self.rows
        );
    }
}
