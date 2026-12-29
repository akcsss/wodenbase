//! Merge two canonical JSONB documents in storage order. Copy untouched
//! subtrees verbatim, including SQL-specific scalar tags. Only object/object
//! conflicts and object patches need to descend into the input.
use super::jsonb::{key_order, T_ARRAY, T_OBJECT};
use super::{uvarint_len, write_uvarint, JsonbRef};
use crate::engine::executor::mem_budget::{try_reserve_vec_hard, ScopedCharge};
use crate::types::QueryError;
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeMode {
    Patch,
    Preserve,
}

pub(crate) fn merge(
    left: JsonbRef<'_>,
    right: JsonbRef<'_>,
    mode: MergeMode,
    memory: &mut ScopedCharge,
) -> Result<Vec<u8>, QueryError> {
    let mut writer = Writer::new(mode, memory);
    writer.node(Some(left), right)?;
    Ok(writer.bytes)
}

struct Writer<'a> {
    bytes: Vec<u8>,
    memory: &'a mut ScopedCharge,
    mode: MergeMode,
    #[cfg(test)]
    comparisons: usize,
}

impl<'a> Writer<'a> {
    fn new(mode: MergeMode, memory: &'a mut ScopedCharge) -> Self {
        Self {
            bytes: Vec::new(),
            memory,
            mode,
            #[cfg(test)]
            comparisons: 0,
        }
    }

    fn reserve(&mut self, extra: usize) -> Result<(), QueryError> {
        let available = self.bytes.capacity() - self.bytes.len();
        if extra > available {
            // Leave room for enclosing headers after a large borrowed value.
            let growth = extra.saturating_add(32).max(self.bytes.capacity().max(64));
            try_reserve_vec_hard(&mut self.bytes, growth, self.memory, "JSON merge")?;
        }
        Ok(())
    }

    fn copy(&mut self, node: JsonbRef<'_>) -> Result<(), QueryError> {
        self.reserve(node.as_bytes().len())?;
        self.bytes.extend_from_slice(node.as_bytes());
        Ok(())
    }

    fn node(&mut self, left: Option<JsonbRef<'_>>, right: JsonbRef<'_>) -> Result<(), QueryError> {
        if right.is_object()
            && (self.mode == MergeMode::Patch || left.is_some_and(|n| n.is_object()))
        {
            return self.object(left, right);
        }
        if self.mode == MergeMode::Preserve {
            if let Some(left) = left {
                // A non-array contributes exactly one item. Arrays concatenate
                // their element payloads, without nesting or decoding them.
                let (a, x) = array_parts(left);
                let (b, y) = array_parts(right);
                self.header(T_ARRAY, a + b, x.len() + y.len())?;
                self.reserve(x.len() + y.len())?;
                self.bytes.extend_from_slice(x);
                self.bytes.extend_from_slice(y);
                return Ok(());
            }
        }
        self.copy(right)
    }

    fn header(&mut self, tag: u8, count: usize, body_len: usize) -> Result<(), QueryError> {
        let payload = uvarint_len(count as u64) + body_len;
        self.reserve(1 + uvarint_len(payload as u64) + uvarint_len(count as u64))?;
        self.bytes.push(tag);
        write_uvarint(&mut self.bytes, payload as u64);
        write_uvarint(&mut self.bytes, count as u64);
        Ok(())
    }

    fn object(
        &mut self,
        left: Option<JsonbRef<'_>>,
        right: JsonbRef<'_>,
    ) -> Result<(), QueryError> {
        // Non-object targets of an object patch act as empty objects.
        let mut a = left.into_iter().flat_map(|n| n.object_iter());
        let mut b = right.object_iter();
        let mut lhs = a.next();
        let mut rhs = b.next();
        let start = self.bytes.len();
        let mut count = 0;
        let mut steps = 0usize;
        loop {
            if steps & 1023 == 0 {
                crate::engine::cancel::check_cancelled()?;
            }
            steps += 1;
            let (key, old, new) = match (lhs, rhs) {
                (Some((x, v)), Some((y, w))) => {
                    #[cfg(test)]
                    {
                        self.comparisons += 1;
                    }
                    match key_order(x.as_bytes(), y.as_bytes()) {
                        Ordering::Less => {
                            lhs = a.next();
                            (x, Some(v), None)
                        }
                        Ordering::Greater => {
                            rhs = b.next();
                            (y, None, Some(w))
                        }
                        Ordering::Equal => {
                            lhs = a.next();
                            rhs = b.next();
                            (x, Some(v), Some(w))
                        }
                    }
                }
                (Some((x, v)), None) => {
                    lhs = a.next();
                    (x, Some(v), None)
                }
                (None, Some((y, w))) => {
                    rhs = b.next();
                    (y, None, Some(w))
                }
                (None, None) => break,
            };
            if self.mode == MergeMode::Patch && new.is_some_and(|v| v.is_null()) {
                continue;
            }
            self.reserve(uvarint_len(key.len() as u64) + key.len())?;
            write_uvarint(&mut self.bytes, key.len() as u64);
            self.bytes.extend_from_slice(key.as_bytes());
            if let Some(value) = new {
                // Even a newly introduced object can contain null deletions.
                self.node(old, value)?;
            } else {
                self.copy(old.expect("left-only member"))?;
            }
            count += 1;
        }
        // Both varints depend on the output after deletions. Move the final
        // header in front of the body once, without a second payload buffer.
        let end = self.bytes.len();
        self.header(T_OBJECT, count, end - start)?;
        let header_len = self.bytes.len() - end;
        self.bytes[start..].rotate_right(header_len);
        Ok(())
    }
}

fn array_parts(node: JsonbRef<'_>) -> (usize, &[u8]) {
    if node.is_array() {
        (
            node.container_len().unwrap_or(0),
            &node.as_bytes()[node.array_payload()],
        )
    } else {
        (1, node.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::json::parse_text;

    #[test]
    fn wide_objects_merge_in_linear_comparisons_and_canonical_order() {
        let n = 4096;
        let encode = |keys: Vec<usize>| {
            let fields = keys
                .into_iter()
                .map(|i| format!(r#""k{i:05}":{i}"#))
                .collect::<Vec<_>>()
                .join(",");
            parse_text(&format!("{{{fields}}}"), 1, "test").unwrap()
        };
        let left = encode((0..2 * n).step_by(2).collect());
        let right = encode((1..2 * n).step_by(2).collect());
        let expected = encode((0..2 * n).collect());
        for mode in [MergeMode::Patch, MergeMode::Preserve] {
            let mut memory = ScopedCharge::tracked();
            let mut writer = Writer::new(mode, &mut memory);
            writer
                .node(
                    Some(JsonbRef::new(&left).unwrap()),
                    JsonbRef::new(&right).unwrap(),
                )
                .unwrap();
            assert_eq!(writer.comparisons, 2 * n - 1);
            assert_eq!(writer.bytes, expected);
        }
    }
}
