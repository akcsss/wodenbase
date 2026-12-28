//! Only mismatched ranges enter this path. Match by complete, length-encoded
//! key bytes, independent of server collation, physical order and chunking.
use super::*;
use mysql_common::io::ParseBuf;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const MAP_BYTES: usize = 96 * 1024 * 1024;
const FANOUT: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Cell<'a> {
    raw: Option<&'a [u8]>,
    decoded: Option<&'a [u8]>,
}

fn cells<'a>(t: &Table, row: &'a [u8]) -> Result<Vec<Cell<'a>>> {
    let mut buf = ParseBuf(row);
    let mut result = Vec::with_capacity(t.columns.len() + t.generated.len());
    for col in t.read_columns() {
        let raw = scan::field(&mut buf)?;
        let decoded = if col.encoded_text() {
            scan::field(&mut buf)?
        } else {
            None
        };
        result.push(Cell { raw, decoded });
    }
    ensure!(buf.0.is_empty(), "extra fields in canonical row");
    Ok(result)
}

fn value(cell: Cell<'_>, col: &schema::Column) -> Value {
    let Some(raw) = cell.raw else {
        return Value::Null;
    };
    let text = |bytes: &[u8]| match std::str::from_utf8(bytes) {
        Ok(s) => json!(s),
        Err(_) => json!({"hex":hex::encode_upper(bytes)}),
    };
    if let Some(decoded) = cell.decoded {
        return json!({"hex":text(raw),"text":text(decoded)});
    }
    if col.hex_input() {
        return json!({"hex":text(raw)});
    }
    if domain::numeric(col) {
        return json!({"ordinal_or_mask":text(raw)});
    }
    if col.spatial() {
        return json!({"srid_wkb":text(raw)});
    }
    text(raw)
}

fn record(t: &Table, row: &[Cell<'_>], key: Option<&[usize]>) -> Value {
    let mut obj = Map::new();
    for (i, col) in t.read_columns().enumerate() {
        if key.is_none_or(|k| k.contains(&i)) {
            obj.insert(col.name.clone(), value(row[i], col));
        }
    }
    Value::Object(obj)
}

fn identity(p: &Plan, row: &[u8], out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    if p.key.is_empty() {
        out.extend_from_slice(row);
        return Ok(());
    }
    let mut buf = ParseBuf(row);
    let mut found = 0;
    for (i, col) in p.table.read_columns().enumerate() {
        let before = buf.0;
        let raw = scan::field(&mut buf)?;
        if col.encoded_text() {
            scan::field(&mut buf)?;
        }
        if p.key.contains(&i) {
            ensure!(raw.is_some(), "NULL in non-null unique key");
            out.extend_from_slice(&before[..before.len() - buf.0.len()]);
            found += 1;
            if found == p.key.len() {
                return Ok(());
            }
        }
    }
    bail!("incomplete row key")
}

pub(super) fn lookup_id(p: &Plan, row: &[u8]) -> Result<Value> {
    Ok(record(
        &p.table,
        &cells(&p.table, row)?,
        (!p.key.is_empty()).then_some(&p.key[..]),
    ))
}

// Use the same representation as diff, including generated columns and
// canonical JSON tags. Only writable cells go into the DML codec.
pub(super) fn writable(t: &Table, row: &[u8]) -> Result<Vec<mysql::Value>> {
    Ok(cells(t, row)?
        .into_iter()
        .take(t.columns.len())
        .map(|cell| {
            cell.raw
                .map_or(mysql::Value::NULL, |b| mysql::Value::Bytes(b.to_vec()))
        })
        .collect())
}

pub(super) fn current_event(
    cfg: &Config,
    p: &Plan,
    source: Option<&[u8]>,
    target: Option<&[u8]>,
    delta: i64,
) -> Result<Option<Value>> {
    let mut report = Report::new(cfg);
    let entry = if p.key.is_empty() {
        Entry {
            copies: delta,
            ..Default::default()
        }
    } else {
        Entry {
            source: source.map(<[u8]>::to_vec),
            target: target.map(<[u8]>::to_vec),
            copies: 0,
        }
    };
    entry.emit(p, source.or(target).unwrap_or_default(), &mut report)?;
    Ok(report.current)
}

#[derive(Default)]
struct Entry {
    source: Option<Vec<u8>>,
    target: Option<Vec<u8>>,
    copies: i64,
}

impl Entry {
    fn emit(&self, p: &Plan, id: &[u8], report: &mut Report<'_>) -> Result<()> {
        let table = &p.table;
        let db = &p.source_db;
        if let (Some(a), Some(b)) = (&self.source, &self.target) {
            if a == b {
                return Ok(());
            }
            let left = cells(table, a)?;
            let right = cells(table, b)?;
            let changed: Vec<_> = table
                .read_columns()
                .enumerate()
                .filter(|(i, _)| left[*i] != right[*i])
                .collect();
            ensure!(!changed.is_empty(), "noncanonical row representation");
            report.summary.modified += 1;
            report.summary.fields += changed.len() as u64;
            return report.event(|| {
                let changes = changed
                    .into_iter()
                    .map(|(i, c)| {
                        json!({
                            "column":c.name,"source":value(left[i],c),"target":value(right[i],c)
                        })
                    })
                    .collect::<Vec<_>>();
                Ok(
                    json!({"database":db,"table":table.file_name(),"kind":"MODIFIED",
                    "key":record(table,&left,Some(&p.key)),"changes":changes}),
                )
            });
        }
        let (missing, count, row) = match (&self.source, &self.target) {
            (Some(a), None) => (true, 1, a.as_slice()),
            (None, Some(b)) => (false, 1, b.as_slice()),
            (None, None) if self.copies != 0 => (self.copies > 0, self.copies.unsigned_abs(), id),
            _ => return Ok(()),
        };
        if missing {
            report.summary.missing += count
        } else {
            report.summary.extra += count
        }
        report.event(|| {
            let values = cells(table, row)?;
            let key = if p.key.is_empty() {
                Value::Null
            } else {
                record(table, &values, Some(&p.key))
            };
            let (kind, side) = if missing {
                ("MISSING", "source")
            } else {
                ("EXTRA", "target")
            };
            Ok(
                json!({"database":db,"table":table.file_name(),"kind":kind,"key":key,
                "count":count,(side):record(table,&values,None)}),
            )
        })
    }
}

// If a range is too large (including a hot composite prefix or an unkeyed
// table), refine it by successive nibbles of the identity hash. Track
// child summaries during the same pass and revisit only unequal children.
#[derive(Default)]
struct Partition {
    entries: BTreeMap<Vec<u8>, Entry>,
    bytes: usize,
    split: bool,
    prefix: u128,
    bits: u32,
    children: [[Contents; FANOUT]; 2],
}

impl Partition {
    fn add(&mut self, side: usize, key: &[u8], row: &[u8], hash: u128, keyed: bool) -> Result<()> {
        let tag = xxhash_rust::xxh3::xxh3_128(key);
        if self.bits != 0 && tag & (u128::MAX >> (128 - self.bits)) != self.prefix {
            return Ok(());
        }
        let bucket = (tag.checked_shr(self.bits).unwrap_or(0) as usize) & (FANOUT - 1);
        let child = &mut self.children[side][bucket];
        child.0 += 1;
        child.1 = child.1.wrapping_add(hash);
        if self.split {
            return Ok(());
        }
        if !self.entries.contains_key(key) {
            self.bytes = self.bytes.saturating_add(key.len() + 160);
        }
        if keyed {
            self.bytes = self.bytes.saturating_add(row.len());
        }
        if self.bytes > MAP_BYTES && self.entries.len() > 1 {
            ensure!(self.bits < 128, "cannot subdivide oversized key group");
            self.split = true;
            self.entries.clear();
            return Ok(());
        }
        let entry = self.entries.entry(key.to_vec()).or_default();
        if keyed {
            let slot = if side == 0 {
                &mut entry.source
            } else {
                &mut entry.target
            };
            ensure!(
                slot.is_none(),
                "duplicate non-null unique key while comparing"
            );
            *slot = Some(row.to_vec());
        } else {
            entry.copies += if side == 0 { 1 } else { -1 };
        }
        Ok(())
    }
}

pub(super) fn compare(
    a: &mut Conn,
    b: &mut Conn,
    p: &Plan,
    index: usize,
    src: Contents,
    dst: Contents,
    report: &mut Report<'_>,
) -> Result<()> {
    let mut stack = vec![(0, 0, [src, dst])];
    while let Some((prefix, bits, expected)) = stack.pop() {
        let mut group = Partition {
            prefix,
            bits,
            ..Default::default()
        };
        let mut key = Vec::new();
        for (side, conn) in [&mut *a, &mut *b].into_iter().enumerate() {
            let mut decoder = data::Decoder::live(&p.table);
            let mut rs = conn.query_iter(p.query(side == 0, index..index + 1))?;
            while let Some(next) = rs.next_text_packet(|packet| -> Result<()> {
                let hash = decoder.consume(packet, &p.table, None)?;
                let row = decoder.canonical_row(packet);
                identity(p, row, &mut key)?;
                group.add(side, &key, row, hash, !p.key.is_empty())
            }) {
                next??;
            }
            drop(rs);
            ensure!(conn.warnings() == 0, "warnings reading difference rows");
            ensure!(
                totals(&group.children[side])? == expected[side],
                "data changed during comparison; stop writes and retry"
            );
        }
        if group.split {
            for i in (0..FANOUT).rev() {
                let x = group.children[0][i];
                let y = group.children[1][i];
                if x != y {
                    stack.push((prefix | ((i as u128) << bits), bits + 4, [x, y]));
                }
            }
        } else {
            for (key, entry) in group.entries {
                entry.emit(p, &key, report)?;
            }
        }
    }
    Ok(())
}

#[test]
fn split_discards_rows_but_keeps_duplicate_sensitive_counts() -> Result<()> {
    let mut group = Partition::default();
    for k in [b"a", b"b"] {
        group.add(0, k, k, 1, false)?;
    }
    group.bytes = MAP_BYTES;
    group.add(0, b"c", b"c", 2, false)?;
    assert!(group.split && group.entries.is_empty());
    group.add(1, b"a", b"a", 1, false)?;
    group.add(1, b"b", b"b", 1, false)?;
    assert_eq!(totals(&group.children[0])?, (3, 4));
    assert_eq!(totals(&group.children[1])?, (2, 2));
    let index = group.children[0]
        .iter()
        .zip(&group.children[1])
        .position(|(l, r)| l != r)
        .unwrap();
    let mut next = Partition {
        prefix: index as u128,
        bits: 4,
        ..Default::default()
    };
    for k in [b"a", b"a", b"b", b"c", b"c"] {
        next.add(0, k, k, 1, false)?;
    }
    next.add(1, b"c", b"c", 1, false)?;
    assert_eq!(next.entries[b"c".as_slice()].copies, 1);
    Ok(())
}
