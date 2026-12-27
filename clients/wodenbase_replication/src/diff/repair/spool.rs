//! Stream both saved and live events into the same private seekable spool.
//! Only compact identity fingerprints and batch offsets survive discovery.
use super::*;
use serde::de::{Error, SeqAccess, Visitor};
use std::io::{Read, Seek, SeekFrom, Write};
use tempfile::SpooledTempFile;

#[derive(Default, Clone, Copy)]
pub(super) struct Block {
    start: u64,
    len: usize,
    count: usize,
}

impl Block {
    pub fn split(self, input: &[u8]) -> Result<[Self; 2]> {
        ensure!(self.count > 1, "cannot split one event");
        let count = self.count / 2;
        let mut events =
            serde_json::Deserializer::from_slice(input).into_iter::<serde::de::IgnoredAny>();
        for _ in 0..count {
            events.next().context("truncated event batch")??;
        }
        let len = events.byte_offset();
        Ok([
            Self {
                start: self.start,
                len,
                count,
            },
            Self {
                start: self.start + len as u64,
                len: self.len - len,
                count: self.count - count,
            },
        ])
    }
}

pub(super) struct Spool(SpooledTempFile);

impl Default for Spool {
    fn default() -> Self {
        Self(tempfile::spooled_tempfile(4 * 1024 * 1024))
    }
}

impl Spool {
    pub fn append(&mut self, bytes: &[u8]) -> Result<Block> {
        let start = self.0.seek(SeekFrom::End(0))?;
        self.0.write_all(bytes)?;
        Ok(Block {
            start,
            len: bytes.len(),
            count: 1,
        })
    }

    pub fn read(&mut self, block: Block) -> Result<Vec<u8>> {
        let mut buf = vec![0; block.len];
        self.0.seek(SeekFrom::Start(block.start))?;
        self.0.read_exact(&mut buf)?;
        Ok(buf)
    }
}

#[derive(Default)]
struct Entries {
    blocks: Vec<Block>,
    seen: HashSet<u128>,
}

#[derive(Default)]
pub(crate) struct Catalog {
    file: Spool,
    entries: BTreeMap<Name, Entries>,
    totals: [u128; 4],
    count: u64,
}

pub(super) type Groups = BTreeMap<Name, Vec<Block>>;

impl Catalog {
    pub(crate) fn push(&mut self, event: Value) -> Result<()> {
        ensure!(
            matches!(
                event["kind"].as_str(),
                Some("MISSING" | "EXTRA" | "MODIFIED")
            ),
            "schema or transfer issues require manual resolution"
        );
        let db = event["database"].as_str().context("missing database")?;
        let table = event["table"].as_str().context("missing table")?;
        ensure!(
            !db.is_empty() && !table.is_empty() && event.get("key").is_some(),
            "incomplete difference"
        );
        let key = &event["key"];
        let mut identity = key;
        match event["kind"].as_str() {
            Some(kind @ ("MISSING" | "EXTRA")) => {
                let missing = kind == "MISSING";
                let row = &event[if missing { "source" } else { "target" }];
                let count = event["count"].as_u64().context("invalid row count")?;
                ensure!(
                    row.is_object() && count > 0 && (key.is_null() || count == 1),
                    "invalid row difference"
                );
                if key.is_null() {
                    identity = row;
                }
                self.totals[usize::from(!missing)] += u128::from(count);
            }
            Some("MODIFIED") => {
                let changes = event["changes"]
                    .as_array()
                    .context("missing field changes")?;
                ensure!(
                    key.is_object() && !changes.is_empty(),
                    "invalid modification"
                );
                self.totals[2] += 1;
                self.totals[3] += changes.len() as u128;
            }
            _ => bail!("schema or transfer issues require manual resolution"),
        }
        let entries = self
            .entries
            .entry((db.to_owned(), table.to_owned()))
            .or_default();
        // A collision can only reject a plan. Actual lookups and verification
        // below use complete keys and complete canonical rows.
        let hash = xxhash_rust::xxh3::xxh3_128(&serde_json::to_vec(identity)?);
        ensure!(
            entries.seen.insert(hash),
            "duplicate repair identity in {db}.{table}"
        );
        let next = self.file.append(&serde_json::to_vec(&event)?)?;
        let (limit, bytes) = if key.is_null() {
            (16384, 16 << 20)
        } else {
            (512, 2 << 20)
        };
        if let Some(last) = entries.blocks.last_mut().filter(|b| {
            b.start + b.len as u64 == next.start && b.count < limit && b.len + next.len <= bytes
        }) {
            last.len += next.len;
            last.count += 1;
        } else {
            entries.blocks.push(next);
        }
        self.count += 1;
        Ok(())
    }

    pub(super) fn finish(self, s: report::Summary) -> Result<(Groups, Spool)> {
        ensure!(
            !s.truncated && s.reported == self.count,
            "repair requires a complete, untruncated diff report"
        );
        ensure!(
            s.issues == 0,
            "schema or transfer issues require manual resolution"
        );
        ensure!(
            self.totals == [s.missing, s.extra, s.modified, s.fields].map(u128::from)
                && u128::from(s.source_rows) + self.totals[1]
                    == u128::from(s.target_rows) + self.totals[0],
            "difference totals do not match report summary"
        );
        let groups = self
            .entries
            .into_iter()
            .map(|(name, e)| (name, e.blocks))
            .collect();
        Ok((groups, self.file))
    }
}

impl<'de> Deserialize<'de> for Catalog {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Events;
        impl<'de> Visitor<'de> for Events {
            type Value = Catalog;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an array of diff events")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Catalog, A::Error> {
                let mut catalog = Catalog::default();
                while let Some(event) = seq.next_element()? {
                    catalog.push(event).map_err(A::Error::custom)?;
                }
                Ok(catalog)
            }
        }
        deserializer.deserialize_seq(Events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_checks_totals_and_cross_batch_duplicates() -> Result<()> {
        let mut catalog = Catalog::default();
        let event = |i: i32| {
            json!({"database":"d","table":"t","key":{"id":i.to_string()},
            "kind":"MISSING","source":{"id":i.to_string()},"count":1})
        };
        for i in 0..1025 {
            catalog.push(event(i))?;
        }
        assert!(catalog.push(event(0)).is_err());
        assert_eq!(catalog.entries.values().next().unwrap().blocks.len(), 3);
        assert!(catalog
            .finish(report::Summary {
                reported: 1025,
                ..Default::default()
            })
            .is_err());
        let mut catalog = Catalog::default();
        catalog.push(json!({"database":"d","table":"bag","key":null,"kind":"EXTRA","count":200000,"target":{"v":null}}))?;
        assert!(catalog
            .finish(report::Summary {
                extra: 200000,
                target_rows: 200000,
                reported: 1,
                ..Default::default()
            })
            .is_ok());
        assert!(Catalog::default()
            .finish(report::Summary {
                truncated: true,
                ..Default::default()
            })
            .is_err());
        assert!(Catalog::default()
            .finish(report::Summary {
                issues: 1,
                ..Default::default()
            })
            .is_err());
        Ok(())
    }
}
