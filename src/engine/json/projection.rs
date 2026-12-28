//! A scan can discard unobserved JSON members when the only consumer is
//! JSON_TABLE over one array of objects. Keep a valid binary document, so
//! the normal converter still handles missing, JSON null and typed scalars.
use super::jsonb::{T_ARRAY, T_OBJECT};
use super::{read_uvarint, write_uvarint, JsonPath, JsonbRef};
use crate::parser::{JsonTableColumnDef, JsonTableSource};
use crate::types::QueryError;

#[derive(Debug, Clone)]
pub struct JsonArrayProjection {
    pub(crate) column: usize,
    array: Option<String>,
    members: Vec<String>,
}

impl JsonArrayProjection {
    pub(crate) fn new(column: usize, source: &JsonTableSource) -> Option<Self> {
        let array = JsonPath::parse(&source.path)
            .ok()?
            .array_member()?
            .map(str::to_owned);
        let mut members = Vec::new();
        for col in &source.columns {
            match col {
                JsonTableColumnDef::Named { path, .. } => {
                    members.push(JsonPath::parse(path).ok()?.member()?.to_owned());
                }
                JsonTableColumnDef::Ordinality { .. } => {}
                JsonTableColumnDef::Nested { .. } => return None,
            }
        }
        if array
            .iter()
            .chain(&members)
            .any(|k| k.len() > u16::MAX as usize)
        {
            return None;
        }
        members.sort_unstable_by(|a, b| super::key_order(a.as_bytes(), b.as_bytes()));
        members.dedup();
        Some(Self {
            column,
            array,
            members,
        })
    }

    /// Fetch node headers and selected values only. Abandon the optional
    /// projection when it would retain a large fraction of the input.
    pub(crate) fn project(
        &self,
        total: usize,
        page: usize,
        read: &mut dyn FnMut(usize, usize) -> Result<Vec<u8>, QueryError>,
    ) -> Result<Option<Vec<u8>>, QueryError> {
        use crate::engine::executor::mem_budget::{
            ControlledMemoryCategory, ControlledMemoryCharge,
        };
        let limit = (total / 4).min(1024 * 1024);
        let Some(_reservation) = ControlledMemoryCharge::try_new_optional(
            ControlledMemoryCategory::StorageScratch,
            4 * limit + 3 * page,
        ) else {
            return Ok(None);
        };
        let mut reader = Window {
            read,
            total,
            page,
            start: 0,
            data: Vec::new(),
        };
        let root = reader.node(0, total)?;
        if root.end != total {
            return Err(invalid());
        }
        let array = if let Some(name) = &self.array {
            if root.tag != T_OBJECT {
                return Ok(None);
            }
            let mut pos = root.body;
            let mut found = None;
            for _ in 0..root.count {
                let key = reader.key(&mut pos, root.end)?;
                let matched = key == Some(name.as_bytes());
                let value = reader.node(pos, root.end)?;
                pos = value.end;
                if matched {
                    found = Some(value);
                    break;
                }
            }
            let Some(array) = found else { return Ok(None) };
            array
        } else {
            root
        };
        if array.tag != T_ARRAY || array.count > limit / 3 {
            return Ok(None);
        }
        let mut pos = array.body;
        let mut values = Vec::new();
        let mut fields = Vec::new();
        for _ in 0..array.count {
            crate::engine::cancel::check_cancelled()?;
            let item = reader.node(pos, array.end)?;
            pos = item.end;
            fields.clear();
            let mut kept = 0;
            // A member path misses on a non-object. An empty object retains
            // that outcome and its original ordinal, even for a JSON null.
            if item.tag == T_OBJECT && !self.members.is_empty() {
                // Both lists use the binary object order (length, then bytes).
                // Once no requested key remains, even the headers of the
                // remaining siblings can be skipped via the item's end.
                let mut pending = self.members.as_slice();
                let mut p = item.body;
                for _ in 0..item.count {
                    let Some(key) = reader.key(&mut p, item.end)? else {
                        // Historical oversized keys sort after all eligible keys.
                        break;
                    };
                    while pending
                        .first()
                        .is_some_and(|k| super::key_order(k.as_bytes(), key).is_lt())
                    {
                        pending = &pending[1..];
                    }
                    let Some(next) = pending.first() else { break };
                    let wanted = next.as_bytes() == key;
                    if wanted {
                        write_uvarint(&mut fields, key.len() as u64);
                        fields.extend_from_slice(key);
                    }
                    let node = reader.node(p, item.end)?;
                    if wanted {
                        if values.len() + fields.len() + (node.end - p) > limit {
                            return Ok(None);
                        }
                        fields.extend_from_slice(reader.bytes(p, node.end - p)?);
                        kept += 1;
                        pending = &pending[1..];
                        if pending.is_empty() {
                            break;
                        }
                    }
                    p = node.end;
                }
            }
            if values.len() + fields.len() + 12 > limit {
                return Ok(None);
            }
            values.push(T_OBJECT);
            write_uvarint(
                &mut values,
                (super::uvarint_len(kept) + fields.len()) as u64,
            );
            write_uvarint(&mut values, kept);
            values.extend_from_slice(&fields);
        }
        if pos != array.end {
            return Err(invalid());
        }
        let mut output =
            Vec::with_capacity(24 + values.len() + self.array.as_ref().map_or(0, String::len));
        let payload = super::uvarint_len(array.count as u64) + values.len();
        if let Some(key) = &self.array {
            let n = key.len() as u64;
            let len = 1
                + super::uvarint_len(n)
                + key.len()
                + 1
                + super::uvarint_len(payload as u64)
                + payload;
            output.push(T_OBJECT);
            write_uvarint(&mut output, len as u64);
            write_uvarint(&mut output, 1);
            write_uvarint(&mut output, n);
            output.extend_from_slice(key.as_bytes());
        }
        output.push(T_ARRAY);
        write_uvarint(&mut output, payload as u64);
        write_uvarint(&mut output, array.count as u64);
        output.extend_from_slice(&values);
        Ok(Some(output))
    }
}

fn invalid() -> QueryError {
    crate::error::catalog::ER_INVALID_JSON_TEXT.error("Invalid binary JSON container")
}
struct Node {
    tag: u8,
    body: usize,
    end: usize,
    count: usize,
}
struct Window<'a> {
    read: &'a mut dyn FnMut(usize, usize) -> Result<Vec<u8>, QueryError>,
    page: usize,
    total: usize,
    start: usize,
    data: Vec<u8>,
}
impl Window<'_> {
    fn bytes(&mut self, pos: usize, len: usize) -> Result<&[u8], QueryError> {
        let end = pos
            .checked_add(len)
            .filter(|&n| n <= self.total)
            .ok_or_else(invalid)?;
        if pos < self.start || end > self.start + self.data.len() {
            self.start = pos / self.page * self.page;
            let size = (end - self.start)
                .max(self.page)
                .min(self.total - self.start);
            self.data = (self.read)(self.start, size)?;
        }
        self.data
            .get(pos - self.start..end - self.start)
            .ok_or_else(invalid)
    }
    fn number(&mut self, pos: &mut usize, end: usize) -> Result<usize, QueryError> {
        let bytes = self.bytes(*pos, end.saturating_sub(*pos).min(10))?;
        let mut len = 0;
        let n = read_uvarint(bytes, &mut len)?;
        *pos += len;
        usize::try_from(n).map_err(|_| invalid())
    }
    fn key(&mut self, pos: &mut usize, end: usize) -> Result<Option<&[u8]>, QueryError> {
        let len = self.number(pos, end)?;
        let start = *pos;
        *pos = start
            .checked_add(len)
            .filter(|&p| p <= end)
            .ok_or_else(invalid)?;
        // JSON column keys are limited to 65535 bytes on write.
        if len > u16::MAX as usize {
            return Ok(None);
        }
        self.bytes(start, len).map(Some)
    }
    fn node(&mut self, pos: usize, end: usize) -> Result<Node, QueryError> {
        let bytes = self.bytes(pos, end.saturating_sub(pos).min(11))?;
        let len = JsonbRef::encoded_len(bytes)?;
        let end = pos
            .checked_add(len)
            .filter(|&p| p <= end)
            .ok_or_else(invalid)?;
        let tag = bytes[0];
        let mut body = pos + 1;
        let mut count = 0;
        if matches!(tag, T_ARRAY | T_OBJECT) {
            self.number(&mut body, end)?;
            count = self.number(&mut body, end)?;
            if count > end - body {
                return Err(invalid());
            }
        }
        Ok(Node {
            tag,
            body,
            end,
            count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::json::{parse_text_opt, to_serde};

    #[test]
    fn json_table_projection_skips_large_siblings_and_preserves_array_positions() {
        let demand = JsonArrayProjection {
            column: 0,
            array: Some("items".into()),
            members: vec!["x".into(), "nested".into()],
        };
        let doc = parse_text_opt(&format!(r#"{{"a":"{}","items":[{{"x":1,"big":"{}","nested":[1,2]}},null,{{"x":null}},{{"x":-10}},false]}}"#,
            "q".repeat(112000),"w".repeat(170000))).unwrap();
        for block in [7, 31, 4096, 16384] {
            let mut bytes = 0;
            let output = demand
                .project(doc.len(), block, &mut |start, len| {
                    bytes += len;
                    Ok(doc[start..start + len].to_vec())
                })
                .unwrap()
                .unwrap();
            assert!(bytes < doc.len() / 4, "read {bytes} of {}", doc.len());
            assert_eq!(
                to_serde(&output).unwrap(),
                serde_json::json!({"items":[{"x":1,"nested":[1,2]}, {}, {"x":null},{"x":-10},{}]})
            );
        }
        let bad = &doc[..doc.len() - 1];
        assert!(demand
            .project(bad.len(), 4096, &mut |s, n| Ok(bad[s..s + n].to_vec()))
            .is_err());
    }

    #[test]
    fn json_table_projection_stops_at_last_requested_member() {
        let demand = JsonArrayProjection {
            column: 0,
            array: None,
            members: vec!["a".into(), "zz".into()],
        };
        let doc = parse_text_opt(&format!(
            r#"[{{"zz":7,"big":"{}","tail":0}}]"#,
            "a".repeat(90000)
        ))
        .unwrap();
        let result = demand
            .project(doc.len(), 4096, &mut |start, len| {
                assert_eq!(start, 0, "unneeded page read after the final requested key");
                Ok(doc[start..start + len].to_vec())
            })
            .unwrap()
            .unwrap();
        assert_eq!(to_serde(&result).unwrap(), serde_json::json!([{"zz":7}]));
    }

    #[test]
    fn json_table_projection_falls_back_for_dense_output() {
        let demand = JsonArrayProjection {
            column: 0,
            array: None,
            members: vec!["payload".into()],
        };
        let doc = parse_text_opt(&format!(r#"[{{"payload":"{}"}}]"#, "a".repeat(80000))).unwrap();
        assert!(demand
            .project(doc.len(), 4096, &mut |s, n| Ok(doc[s..s + n].to_vec()))
            .unwrap()
            .is_none());
    }
}
