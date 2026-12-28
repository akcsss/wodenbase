use super::*;
use mysql_common::io::ParseBuf;
use std::ops::Range;

// Statistics size the bins, never define coverage. The outside bins
// include keys below MIN and above MAX to catch target-only rows.
pub(crate) struct Ranges {
    column: usize,
    start: i128,
    width: u64,
    pub count: usize,
}

impl Ranges {
    pub(super) fn plan(c: &mut Conn, t: &Table, key: &[usize]) -> Result<Option<Self>> {
        let Some(&column) = key.first() else {
            return Ok(None);
        };
        // For computed or auxiliary fields a raw wire ordinal can differ
        // from the logical column index. Use the full-table fallback.
        if !t.native_digest() {
            return Ok(None);
        }
        let field = &t.columns[column];
        if !matches!(
            field
                .sql_type
                .split(['(', ' '])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint"
        ) {
            return Ok(None);
        }
        if (1..=16_384).contains(&t.rows) {
            return Ok(None);
        }
        let k = ident(&field.name);
        let bounds = format!("SELECT MIN({k}), MAX({k}) FROM {}", ident(&t.name));
        let Some((Some(a), Some(b))) =
            c.query_first::<(Option<String>, Option<String>), _>(bounds)?
        else {
            return Ok(None);
        };
        let (lo, hi) = (a.parse::<i128>()?, b.parse::<i128>()?);
        Ok(Self::bounds(column, lo, hi, t.rows))
    }

    fn bounds(column: usize, lo: i128, hi: i128, rows: u64) -> Option<Self> {
        if lo >= hi {
            return None;
        }
        let span = (hi - lo + 1) as u128;
        let wanted = if rows == 0 {
            64
        } else {
            rows.div_ceil(16_384).clamp(2, 4096)
        };
        let width = span.div_ceil(wanted as u128);
        let count = span.div_ceil(width) as usize;
        Some(Self {
            column,
            start: lo,
            width: width as u64,
            count,
        })
    }

    pub fn suffix(&self) -> String {
        format!(
            " RANGES {} {} {} {}",
            self.column + 1,
            self.start,
            self.width,
            self.count
        )
    }

    fn bucket(&self, packet: &[u8]) -> Result<usize> {
        let mut buf = ParseBuf(packet);
        for _ in 0..self.column {
            field(&mut buf)?;
        }
        let bytes = field(&mut buf)?.context("unexpected NULL in range key")?;
        let id = std::str::from_utf8(bytes)?.parse::<i128>()?;
        Ok(
            ((id - self.start).max(0) / i128::from(self.width)).min(self.count as i128 - 1)
                as usize,
        )
    }

    fn predicate(&self, k: &str, range: Range<usize>) -> String {
        let at = |n: usize| self.start + i128::from(self.width) * n as i128;
        match (range.start == 0, range.end == self.count) {
            (true, true) => String::new(),
            (true, false) => format!(" WHERE {k}<{}", at(range.end)),
            (false, true) => format!(" WHERE {k}>={}", at(range.start)),
            _ => format!(" WHERE {k}>={} AND {k}<{}", at(range.start), at(range.end)),
        }
    }
}

pub(super) fn field<'a>(buf: &mut ParseBuf<'a>) -> Result<Option<&'a [u8]>> {
    match buf.0.first() {
        Some(0xfb) => {
            buf.eat_u8();
            Ok(None)
        }
        None | Some(0xff) => bail!("missing or malformed field"),
        _ => Ok(Some(buf.checked_eat_lenenc_str().context("short field")?)),
    }
}

impl Plan {
    pub(super) fn query(&self, source: bool, range: Range<usize>) -> String {
        let mut query = self.select(source);
        if let Some(r) = &self.ranges {
            query.push_str(&r.predicate(&ident(&self.table.columns[r.column].name), range));
        }
        query
    }
    pub(crate) fn scan(
        &self,
        c: &mut Conn,
        source: bool,
        range: Range<usize>,
    ) -> Result<Vec<Contents>> {
        let mut bins = vec![(0u64, 0u128); range.len()];
        let mut decoder = data::Decoder::live(&self.table);
        let mut result = c.query_iter(self.query(source, range.clone()))?;
        while let Some(row) = result.next_text_packet(|packet| -> Result<()> {
            let i = match &self.ranges {
                Some(r) => r.bucket(packet)?,
                None => 0,
            };
            ensure!(range.contains(&i), "row outside scheduled range");
            let bin = &mut bins[i - range.start];
            bin.0 += 1;
            bin.1 = bin
                .1
                .wrapping_add(decoder.consume(packet, &self.table, None)?);
            Ok(())
        }) {
            row??;
        }
        drop(result);
        ensure!(
            c.warnings() == 0,
            "warnings during live scan of {}",
            self.table.name
        );
        Ok(bins)
    }
}

pub(super) fn source(cfg: &Config, plans: &[Plan]) -> Result<Vec<Vec<Contents>>> {
    let mut jobs = Vec::new();
    let mut bins = Vec::new();
    for (i, p) in plans.iter().enumerate() {
        let count = p.count();
        bins.push(vec![(0u64, 0u128); count]);
        let step = count.div_ceil(cfg.threads * 8);
        for lo in (0..count).step_by(step) {
            jobs.push((i, lo..(lo + step).min(count)));
        }
    }
    let results = parallel(cfg, jobs, |c, (i, range)| {
        let lo = range.start;
        let data = plans[i].scan(c, true, range).with_context(|| {
            format!(
                "scanning MySQL {}.{}",
                cfg.database,
                plans[i].table.file_name()
            )
        })?;
        Ok((i, lo, data))
    })?;
    for (i, lo, values) in results {
        bins[i][lo..lo + values.len()].copy_from_slice(&values);
    }
    Ok(bins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysql_common::io::BufMutExt;

    fn packet(id: i128) -> Vec<u8> {
        let mut p = vec![0xfb];
        p.put_lenenc_str(id.to_string().as_bytes());
        p
    }

    #[test]
    fn open_ends_cover_signed_and_unsigned_keys() -> Result<()> {
        let r = Ranges::bounds(1, -10, 29, 65536).unwrap();
        assert_eq!(r.suffix(), " RANGES 2 -10 10 4");
        for (key, slot) in [
            (i64::MIN as i128, 0),
            (-10, 0),
            (-1, 0),
            (0, 1),
            (9, 1),
            (10, 2),
            (20, 3),
            (u64::MAX as i128, 3),
        ] {
            assert_eq!(r.bucket(&packet(key))?, slot);
        }
        assert_eq!(r.predicate("k", 0..1), " WHERE k<0");
        assert_eq!(r.predicate("k", 1..3), " WHERE k>=0 AND k<20");
        assert_eq!(r.predicate("k", 3..4), " WHERE k>=20");
        assert_eq!(r.predicate("k", 0..4), "");
        assert!(r.bucket(&[0xfb, 0xfb]).is_err());
        let full = Ranges::bounds(1, 0, u64::MAX as i128, u64::MAX).unwrap();
        assert_eq!(full.count, 4096);
        assert_eq!(full.bucket(&packet(u64::MAX as i128))?, 4095);
        assert!(Ranges::bounds(0, 1, 1, 1_000_000).is_none());
        Ok(())
    }
}
