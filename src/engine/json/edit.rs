//! Edits operate on the expression's private JSONB buffer. Resolve each
//! path against the result of the preceding edit. No references into the
//! buffer survive a resize, only offsets of physical containers do.
use super::jsonb::{key_order, T_ARRAY};
use super::{read_uvarint, uvarint_len, write_uvarint, ConcreteLeg, JsonbRef};
use crate::engine::executor::mem_budget::{try_reserve_vec_hard, ScopedCharge};
use crate::error::catalog;
use crate::types::QueryError;
use smallvec::SmallVec;
use std::cmp::Ordering;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mutation {
    Set,
    Insert,
    Replace,
    Remove,
    ArrayAppend,
    ArrayInsert,
}

pub(crate) struct Editor {
    bytes: Vec<u8>,
    growth: ScopedCharge,
}

// The tag never changes on an ancestor. The payload length includes the
// count varint but not the tag or the length varint itself.
struct Parent {
    header: Range<usize>,
    body_len: usize,
    count: usize,
}

impl Parent {
    fn new(node: JsonbRef<'_>, base: usize) -> Result<Self, QueryError> {
        let start = node.identity() - base;
        let bytes = node.as_bytes();
        let mut pos = 1;
        read_uvarint(bytes, &mut pos)?;
        let count = read_uvarint(bytes, &mut pos)? as usize;
        Ok(Self {
            header: start + 1..start + pos,
            body_len: bytes.len() - pos,
            count,
        })
    }
}

enum Change<'a> {
    Replace(Range<usize>),
    Remove(Range<usize>),
    Insert(usize, Option<&'a str>),
    Wrap(Range<usize>, bool),
}

fn index(leg: &ConcreteLeg<'_>, len: usize) -> Option<usize> {
    match leg {
        ConcreteLeg::Index(i) => Some(*i),
        ConcreteLeg::IndexFromLast(n) => len.checked_sub(1)?.checked_sub(*n),
        ConcreteLeg::Member(_) => None,
    }
}

fn locate<'p>(
    root: JsonbRef<'_>,
    legs: &[ConcreteLeg<'p>],
    mode: Mutation,
    parents: &mut SmallVec<[Parent; 8]>,
) -> Result<Option<Change<'p>>, QueryError> {
    use Mutation::*;
    let base = root.identity();
    let can_insert = matches!(mode, Set | Insert);
    let mut node = root;
    // Removal includes the key. Virtual singleton indices leave the
    // physical member/element start and parent chain unchanged.
    let mut entry = 0;
    for (i, leg) in legs.iter().enumerate() {
        let last = i + 1 == legs.len();
        let start = node.identity() - base;
        let end = start + node.as_bytes().len();
        if let ConcreteLeg::Member(key) = leg {
            if !node.is_object() {
                return Ok(None);
            }
            let parent = Parent::new(node, base)?;
            entry = parent.header.end;
            parents.push(parent);
            let mut found = None;
            for (i, (name, child)) in node.object_iter().enumerate() {
                if i & 1023 == 1023 {
                    crate::engine::cancel::check_cancelled()?;
                }
                match key_order(name.as_bytes(), key.as_bytes()) {
                    Ordering::Less => entry = child.identity() - base + child.as_bytes().len(),
                    Ordering::Equal => {
                        found = Some(child);
                        break;
                    }
                    Ordering::Greater => break,
                }
            }
            let Some(child) = found else {
                return Ok((last && can_insert).then_some(Change::Insert(entry, Some(key))));
            };
            node = child;
        } else if node.is_array() {
            let parent = Parent::new(node, base)?;
            let len = parent.count;
            parents.push(parent);
            // An index before the beginning inserts at zero. An index
            // past the end inserts at the end. Only ARRAY_INSERT shifts
            // an existing element to make room at an in-range position.
            let resolved = index(leg, len);
            let existing = resolved.filter(|&idx| idx < len);
            let insert = last && (mode == ArrayInsert || (can_insert && existing.is_none()));
            if !insert && existing.is_none() {
                return Ok(None);
            }
            let pos = resolved.unwrap_or(0).min(len);
            if pos == len {
                return Ok(Some(Change::Insert(end, None)));
            }
            let Some(child) = node.index(pos) else {
                return Err(super::invalid_json_text(1, "JSON"));
            };
            entry = child.identity() - base;
            if insert {
                return Ok(Some(Change::Insert(entry, None)));
            }
            node = child;
        } else if mode == ArrayInsert {
            // ARRAY_INSERT requires a real array at every index leg.
            return Ok(None);
        } else if index(leg, 1) != Some(0) {
            return Ok((last && can_insert).then_some(Change::Wrap(
                start..end,
                matches!(leg, ConcreteLeg::IndexFromLast(_)),
            )));
        }
    }
    let start = node.identity() - base;
    let end = start + node.as_bytes().len();
    Ok(match mode {
        Set | Replace => Some(Change::Replace(start..end)),
        Remove if !parents.is_empty() => Some(Change::Remove(entry..end)),
        ArrayAppend if node.is_array() => {
            parents.push(Parent::new(node, base)?);
            Some(Change::Insert(end, None))
        }
        ArrayAppend => Some(Change::Wrap(start..end, false)),
        _ => None,
    })
}

impl Editor {
    pub(crate) fn new(bytes: Vec<u8>) -> Result<Self, QueryError> {
        JsonbRef::new(&bytes)?;
        Ok(Self {
            bytes,
            growth: ScopedCharge::new(0),
        })
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.bytes
    }

    /// Replace a contiguous region. The two slices let an inserted key and
    /// its value share one tail move. Equal-width writes never move the tail.
    fn splice(
        &mut self,
        range: Range<usize>,
        prefix: &[u8],
        value: &[u8],
    ) -> Result<(), QueryError> {
        let len = prefix.len() + value.len();
        let old_len = self.bytes.len();
        let dest = range.start + len;
        if len > range.len() {
            let extra = len - range.len();
            if extra > self.bytes.capacity() - old_len {
                // Leave bounded slack for header growth and later edits in
                // this call without doubling a large input for a tiny insert.
                let growth = extra.saturating_add((old_len / 8).clamp(32, 4096));
                self.growth.cover(self.bytes.capacity())?;
                try_reserve_vec_hard(
                    &mut self.bytes,
                    growth,
                    &mut self.growth,
                    "JSON modification",
                )?;
            }
            self.bytes.resize(old_len + extra, 0);
        }
        if range.end != dest {
            self.bytes.copy_within(range.end..old_len, dest);
            self.bytes.truncate(dest + (old_len - range.end));
        }
        let split = range.start + prefix.len();
        self.bytes[range.start..split].copy_from_slice(prefix);
        self.bytes[split..dest].copy_from_slice(value);
        Ok(())
    }

    pub(crate) fn apply(
        &mut self,
        path: &str,
        mode: Mutation,
        value: &[u8],
    ) -> Result<(), QueryError> {
        if mode != Mutation::Remove {
            JsonbRef::new(value)?;
        }
        let parsed = crate::engine::func_cache::cached_json_path(path)?;
        let legs = parsed.concrete_legs()?;
        if mode == Mutation::Remove && legs.is_empty() {
            return Err(catalog::ER_JSON_VACUOUS_PATH
                .error("The path expression '$' is not allowed in this context."));
        }
        if mode == Mutation::ArrayInsert
            && !matches!(
                legs.last(),
                Some(ConcreteLeg::Index(_) | ConcreteLeg::IndexFromLast(_))
            )
        {
            return Err(catalog::ER_INVALID_JSON_PATH_ARRAY_CELL.error(format!(
                "A path expression is not a path to a cell in an array in '{path}'."
            )));
        }
        let mut parents = SmallVec::new();
        let root = JsonbRef::new(&self.bytes)?;
        let Some(change) = locate(root, &legs, mode, &mut parents)? else {
            return Ok(());
        };
        let before = self.bytes.len();
        let mut header = Vec::new();
        let count_delta = match change {
            Change::Replace(range) => {
                self.splice(range, &[], value)?;
                0
            }
            Change::Remove(range) => {
                self.splice(range, &[], &[])?;
                -1
            }
            Change::Insert(at, key) => {
                if let Some(key) = key {
                    write_uvarint(&mut header, key.len() as u64);
                    header.extend_from_slice(key.as_bytes());
                }
                self.splice(at..at, &header, value)?;
                1
            }
            Change::Wrap(range, prepend) => {
                header.push(T_ARRAY);
                write_uvarint(&mut header, (1 + range.len() + value.len()) as u64);
                write_uvarint(&mut header, 2);
                if prepend {
                    self.splice(range.start..range.start, &header, value)?;
                } else {
                    self.splice(range.end..range.end, &[], value)?;
                    self.splice(range.start..range.start, &header, &[])?;
                }
                0
            }
        };
        // Repair inner headers first. A length or count crossing a varint
        // boundary contributes to every outer payload's length.
        for (depth, parent) in parents.into_iter().rev().enumerate() {
            if self.bytes.len() == before {
                break;
            }
            let count = if depth == 0 {
                parent
                    .count
                    .checked_add_signed(count_delta)
                    .ok_or_else(|| super::invalid_json_text(1, "JSON"))?
            } else {
                parent.count
            };
            let body_len = parent
                .body_len
                .checked_add(self.bytes.len())
                .and_then(|n| n.checked_sub(before))
                .ok_or_else(|| super::invalid_json_text(1, "JSON"))?;
            header.clear();
            write_uvarint(&mut header, (body_len + uvarint_len(count as u64)) as u64);
            write_uvarint(&mut header, count as u64);
            self.splice(parent.header, &header, &[])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::json::{from_serde, parse_text, to_text};
    use serde_json::json;

    fn encoded(text: &str) -> Vec<u8> {
        parse_text(text, 1, "test").unwrap()
    }

    #[test]
    fn unchanged_and_fixed_width_edits_reuse_the_input_allocation() {
        let input = from_serde(&json!({"a":1,"payload":"q".repeat(1<<20)}));
        let original = input.as_ptr();
        let mut doc = Editor::new(input).unwrap();
        let new = encoded("7");
        for (mode, path) in [
            (Mutation::Replace, "$.missing"),
            (Mutation::Insert, "$.a"),
            (Mutation::Set, "$.missing.a"),
            (Mutation::Remove, "$.missing"),
            (Mutation::ArrayAppend, "$.missing"),
            (Mutation::ArrayInsert, "$.a[0]"),
        ] {
            doc.apply(path, mode, &new).unwrap();
            assert_eq!(doc.bytes.as_ptr(), original);
            assert_eq!(doc.growth.charged(), 0);
        }
        doc.apply("$.a", Mutation::Set, &new).unwrap();
        let out = doc.finish();
        assert_eq!(out.as_ptr(), original);
        let root = JsonbRef::new(&out).unwrap();
        assert_eq!(root.get("a").unwrap().as_i64(), Some(7));
        assert_eq!(
            root.get("payload").unwrap().as_str().unwrap().len(),
            1 << 20
        );
    }

    #[test]
    fn count_and_payload_varint_boundaries_round_trip_byte_for_byte() {
        for n in [127, 16383] {
            let mut values = vec![json!(null); n];
            let original = from_serde(&json!({"outer":[values],"tail":true}));
            let mut doc = Editor::new(original.clone()).unwrap();
            doc.apply("$.outer[0]", Mutation::ArrayAppend, &encoded("9"))
                .unwrap();
            values.push(json!(9));
            assert_eq!(
                doc.bytes,
                from_serde(&json!({"outer":[values],"tail":true}))
            );
            doc.apply("$.outer[0][last]", Mutation::Remove, &[])
                .unwrap();
            assert_eq!(doc.bytes, original);
            let key = "a".repeat(n);
            let path = format!("$.{key}");
            doc.apply(&path, Mutation::Insert, &encoded("3")).unwrap();
            assert_eq!(
                JsonbRef::new(&doc.bytes)
                    .unwrap()
                    .get(&key)
                    .unwrap()
                    .as_i64(),
                Some(3)
            );
            doc.apply(&path, Mutation::Remove, &[]).unwrap();
            assert_eq!(doc.bytes, original);
        }
        let original = encoded(r#"{"z":1,"a":{"v":[0,42]}}"#);
        for n in [
            116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 16384,
        ] {
            let text = "x".repeat(n);
            let mut doc = Editor::new(original.clone()).unwrap();
            doc.apply("$.a.v[0]", Mutation::Replace, &from_serde(&json!(text)))
                .unwrap();
            assert_eq!(doc.bytes, from_serde(&json!({"a":{"v":[text,42]},"z":1})));
            doc.apply("$.a.v[0]", Mutation::Replace, &encoded("0"))
                .unwrap();
            assert_eq!(doc.finish(), original);
        }
    }

    #[test]
    fn object_insertions_keep_length_then_byte_order_and_exact_counts() {
        let mut doc = Editor::new(encoded("{}")).unwrap();
        for i in (0..128).rev() {
            doc.apply(
                &format!("$.k{i}"),
                Mutation::Insert,
                &encoded(&i.to_string()),
            )
            .unwrap();
        }
        let expected: serde_json::Value = (0..128).map(|i| (format!("k{i}"), json!(i))).collect();
        assert_eq!(doc.bytes, from_serde(&expected));
        for i in 0..128 {
            doc.apply(&format!("$.k{i}[last]"), Mutation::Remove, &[])
                .unwrap();
        }
        assert_eq!(to_text(&doc.finish()), "{}");
    }
}
