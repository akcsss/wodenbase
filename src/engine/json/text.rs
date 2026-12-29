//! Borrow the original numeric lexemes for documents that need exact wide
//! integers. Serde still owns the grammar, escapes, float parsing and recursion
//! limit. The same visitor can validate text without retaining any JSON nodes.
use super::jsonb::*;
use super::{uvarint_len, write_uvarint};
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// A lexical cursor, not a validator. A successful serde parse consumes
/// numbers in input order, including values shadowed by duplicate keys.
struct Numbers<'a>(&'a str);

impl<'a> Iterator for Numbers<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.0.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    i += 1;
                    while i < bytes.len() {
                        let byte = bytes[i];
                        i += 1;
                        match byte {
                            b'\\' => i += 1,
                            b'"' => break,
                            _ => {}
                        }
                    }
                }
                b'-' | b'0'..=b'9' => {
                    let start = i;
                    i += 1;
                    while i < bytes.len()
                        && matches!(bytes[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                    {
                        i += 1;
                    }
                    let token = &self.0[start..i];
                    self.0 = &self.0[i..];
                    return Some(token);
                }
                _ => i += 1,
            }
        }
        self.0 = "";
        None
    }
}

pub(super) fn has_wide_integer(text: &str) -> bool {
    text.len() >= 20
        && Numbers(text).any(|token| {
            token.len() >= 20
                && !token.contains(['.', 'e', 'E'])
                && if token.starts_with('-') {
                    token.parse::<i64>().is_err()
                } else {
                    token.parse::<u64>().is_err()
                }
        })
}

struct Reader<'a, const WRITE: bool> {
    numbers: Numbers<'a>,
    out: Vec<u8>,
    scratch: Vec<u8>,
}

pub(super) fn read<const WRITE: bool>(text: &str) -> serde_json::Result<(Vec<u8>, usize)> {
    let mut reader = Reader::<WRITE> {
        numbers: Numbers(text),
        out: Vec::with_capacity(if WRITE { text.len() } else { 0 }),
        scratch: Vec::new(),
    };
    let mut de = serde_json::Deserializer::from_str(text);
    let depth = (&mut reader).deserialize(&mut de)?;
    de.end()?;
    Ok((reader.out, depth))
}

impl<const WRITE: bool> Reader<'_, WRITE> {
    fn header(&mut self, start: usize, tag: u8, count: usize) {
        let end = self.out.len();
        let payload = end - start + uvarint_len(count as u64);
        self.out.push(tag);
        write_uvarint(&mut self.out, payload as u64);
        write_uvarint(&mut self.out, count as u64);
        let header_len = self.out.len() - end;
        self.out[start..].rotate_right(header_len);
    }

    fn fixed(&mut self, tag: u8, bytes: [u8; 8]) {
        self.out.push(tag);
        self.out.extend_from_slice(&bytes);
    }
}

impl<'de, const WRITE: bool> DeserializeSeed<'de> for &mut Reader<'_, WRITE> {
    type Value = usize;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<usize, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de, const WRITE: bool> Visitor<'de> for &mut Reader<'_, WRITE> {
    // Number of nested containers, excluding the scalar leaf.
    type Value = usize;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, b: bool) -> Result<usize, E> {
        if WRITE {
            self.out.push(if b { T_TRUE } else { T_FALSE });
        }
        Ok(0)
    }
    fn visit_unit<E>(self) -> Result<usize, E> {
        if WRITE {
            self.out.push(T_NULL);
        }
        Ok(0)
    }
    fn visit_str<E>(self, s: &str) -> Result<usize, E> {
        if WRITE {
            write_text_scalar(T_STRING, s, &mut self.out);
        }
        Ok(0)
    }
    fn visit_u64<E>(self, n: u64) -> Result<usize, E> {
        if WRITE {
            self.numbers.next();
            self.fixed(
                if n > u64::from(u32::MAX) {
                    T_U64
                } else {
                    T_I64
                },
                n.to_le_bytes(),
            );
        }
        Ok(0)
    }
    fn visit_i64<E>(self, n: i64) -> Result<usize, E> {
        if WRITE {
            self.numbers.next();
            self.fixed(T_I64, n.to_le_bytes());
        }
        Ok(0)
    }
    fn visit_f64<E: Error>(self, n: f64) -> Result<usize, E> {
        if WRITE {
            let token = self
                .numbers
                .next()
                .ok_or_else(|| E::custom("missing JSON number"))?;
            if token == "-0" {
                self.fixed(T_I64, 0i64.to_le_bytes());
            } else if !token.contains(['.', 'e', 'E']) {
                if token.trim_start_matches('-').len() <= 65 {
                    write_text_scalar(T_DECIMAL, token, &mut self.out);
                } else {
                    // Preserve the previous finite DOUBLE fallback for >65 digits.
                    let value = token.parse::<f64>().map_err(E::custom)?;
                    if !value.is_finite() {
                        return Err(E::custom("number out of range"));
                    }
                    self.fixed(T_F64, value.to_le_bytes());
                }
            } else {
                self.fixed(T_F64, n.to_le_bytes());
            }
        }
        Ok(0)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
        let start = self.out.len();
        let mut count = 0;
        let mut depth = 0;
        while let Some(d) = seq.next_element_seed(&mut *self)? {
            depth = depth.max(d);
            count += 1;
        }
        if WRITE {
            self.header(start, T_ARRAY, count);
        }
        Ok(depth + 1)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<usize, A::Error> {
        if !WRITE {
            let mut depth = 0;
            while map.next_key_seed(&mut *self)?.is_some() {
                depth = depth.max(map.next_value_seed(&mut *self)?);
            }
            return Ok(depth + 1);
        }
        // Only this level's keys and byte ranges are retained. Already
        // canonical objects need neither a sort nor an extra payload copy.
        let start = self.out.len();
        let mut fields = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            let pos = self.out.len();
            write_uvarint(&mut self.out, key.len() as u64);
            self.out.extend_from_slice(key.as_bytes());
            let depth = map.next_value_seed(&mut *self)?;
            fields.push((key, pos..self.out.len(), depth));
        }
        if !fields
            .windows(2)
            .all(|w| key_order(w[0].0.as_bytes(), w[1].0.as_bytes()).is_lt())
        {
            fields.sort_unstable_by(|a, b| {
                key_order(a.0.as_bytes(), b.0.as_bytes()).then_with(|| b.1.start.cmp(&a.1.start))
            });
            fields.dedup_by(|a, b| a.0 == b.0);
            self.scratch.clear();
            for (_, range, _) in &fields {
                self.scratch.extend_from_slice(&self.out[range.clone()]);
            }
            self.out.truncate(start);
            self.out.extend_from_slice(&self.scratch);
        }
        self.header(start, T_OBJECT, fields.len());
        Ok(1 + fields.iter().map(|f| f.2).max().unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_document, parse_text, to_text, validate_text, JsonType, JsonbRef};
    use super::*;

    #[test]
    fn wide_jsonb_preserves_token_positions_and_key_order() {
        let text = r#"{"zz":-0,"n":18446744073709551616,"n":-9223372036854775809,"a":["123\"456",1e-4,18446744073709551615,18446744073709551616,-0.0,{"x9":4294967296}],"9":"7"}"#;
        let bytes = parse_text(text, 1, "test").unwrap();
        let root = JsonbRef::new(&bytes).unwrap();
        root.validate().unwrap();
        assert_eq!(
            root.object_iter().map(|(k, _)| k).collect::<Vec<_>>(),
            ["9", "a", "n", "zz"]
        );
        assert_eq!(
            root.get("n").unwrap().number_text().unwrap(),
            "-9223372036854775809"
        );
        assert_eq!(root.get("zz").unwrap().as_i64(), Some(0));
        let a = root.get("a").unwrap();
        assert_eq!(a.index(1).unwrap().as_f64(), Some(0.0001));
        assert_eq!(a.index(2).unwrap().as_u64(), Some(u64::MAX));
        assert_eq!(
            a.index(3).unwrap().number_text().unwrap(),
            "18446744073709551616"
        );
        assert_eq!(
            a.index(4).unwrap().as_f64().unwrap().to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(
            a.index(5).unwrap().get("x9").unwrap().json_type(),
            JsonType::UnsignedInteger
        );
    }

    #[test]
    fn wide_integer_boundaries_and_nested_documents() {
        let exact = "9".repeat(65);
        for sign in ["", "-"] {
            let value = format!("{sign}{exact}");
            let bytes = parse_text(&value, 1, "test").unwrap();
            assert_eq!(to_text(&bytes), value);
            assert_eq!(
                JsonbRef::new(&bytes).unwrap().json_type(),
                JsonType::Decimal
            );
            let bytes = parse_text(&format!("{value}0"), 1, "test").unwrap();
            assert_eq!(JsonbRef::new(&bytes).unwrap().json_type(), JsonType::Double);
        }
        for n in [0, 1, 24, 99, 100, 101, 128] {
            let input = format!("{}{}{}", r#"{"k":"#.repeat(n), exact, "}".repeat(n));
            if n <= 100 {
                let bytes = parse_text(&input, 1, "test").unwrap();
                assert_eq!(to_text(&bytes).replace(' ', ""), input);
                JsonbRef::new(&bytes).unwrap().validate().unwrap();
            } else {
                assert_eq!(parse_text(&input, 1, "test").unwrap_err().code(), 3157);
            }
        }
        assert!(!has_wide_integer(
            r#"{"12345678901234567890":"18446744073709551616","n":1.234567890123456789e20}"#
        ));
    }

    #[test]
    fn validating_visitor_matches_serde_on_escapes_numbers_and_trailing_text() {
        for text in [
            "null",
            "-0",
            "1e-999",
            "1e999",
            "01",
            "[1,]",
            r#"["\ud800"]"#,
            r#"{"\ud800":0}"#,
            r#"{"1":true,"2":"\u4e2d","a":[{}]}"#,
            r#"{"x":1,"x":2}"#,
            r#"["\uD83D\uDE00"]"#,
            r#"{"a":18446744073709551616}false"#,
        ] {
            assert_eq!(
                validate_text(text, 1, "test").err().map(|e| e.code()),
                parse_document(text, 1, "test").err().map(|e| e.code()),
                "{text}"
            );
        }
    }
}
