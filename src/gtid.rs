//! Shared GTID interval operations for the source and replica.
//! Input validation remains the responsibility of each protocol boundary.

use std::collections::BTreeMap;
use std::fmt::Write as _;

type IntervalMap = BTreeMap<String, Vec<(u64, u64)>>;

// SID blocks transmit the exclusive upper bound as a signed 64-bit value.
pub(crate) const MAX_GNO: u64 = i64::MAX as u64 - 1;

/// A normalized set reused across a dump connection or a history scan.
#[derive(Debug, Default)]
pub(crate) struct GtidSet(IntervalMap);

impl GtidSet {
    pub(crate) fn parse(value: &str) -> Self {
        Self(parse_gtid_interval_map(value))
    }

    pub(crate) fn insert(&mut self, gtid: &str) {
        let Some((uuid, gno)) = parse_single_gtid(gtid) else {
            return;
        };
        let ranges = self.0.entry(uuid).or_default();
        if let Some((lo, hi)) = ranges.last_mut() {
            if gno >= *lo && gno <= hi.saturating_add(1) {
                *hi = (*hi).max(gno);
                return;
            }
        }
        let ordered = ranges.last().is_none_or(|&(_, hi)| gno > hi);
        ranges.push((gno, gno));
        if !ordered {
            merge_intervals(ranges);
        }
    }

    pub(crate) fn render(&self) -> String {
        format_gtid_interval_map(&self.0)
    }

    pub(crate) fn covers(&self, gtids: &str) -> bool {
        parse_gtid_interval_map(gtids).iter().all(|(sid, need)| {
            let Some(have) = self.0.get(sid) else {
                return false;
            };
            need.iter().all(|&(lo, hi)| {
                let idx = have.partition_point(|&(_, b)| b < lo);
                have.get(idx).is_some_and(|&(a, b)| a <= lo && b >= hi)
            })
        })
    }

    pub(crate) fn contains(&self, gtid: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let Some((sid, gno)) = gtid.split_once(':') else {
            return false;
        };
        let Ok(gno) = gno.parse::<u64>() else {
            return false;
        };
        let Some(intervals) = self.0.get(sid).or_else(|| {
            if sid.bytes().any(|byte| byte.is_ascii_uppercase()) {
                self.0.get(&sid.to_ascii_lowercase())
            } else {
                None
            }
        }) else {
            return false;
        };
        let idx = intervals.partition_point(|(_, hi)| *hi < gno);
        intervals.get(idx).is_some_and(|(lo, _)| *lo <= gno)
    }
}

pub(crate) fn append_gtid(set: &str, gtid: &str) -> String {
    let Some((uuid, gno)) = parse_single_gtid(gtid) else {
        return set.to_string();
    };
    // A single canonical interval is the common case on both ends. Avoid
    // building a map and sorting it on every consecutive transaction.
    if let Some((sid, range)) = set.split_once(':') {
        if uuid == sid && !range.contains([',', ':']) {
            let (lo, hi) = range.split_once('-').unwrap_or((range, range));
            if let (Ok(lo), Ok(hi)) = (lo.parse::<u64>(), hi.parse::<u64>()) {
                if lo <= hi && gno >= lo.saturating_sub(1) && gno <= hi.saturating_add(1) {
                    let (lo, hi) = (lo.min(gno), hi.max(gno));
                    return if lo == hi {
                        format!("{sid}:{lo}")
                    } else {
                        format!("{sid}:{lo}-{hi}")
                    };
                }
            }
        }
    }
    let mut parsed = parse_gtid_interval_map(set);
    let intervals = parsed.entry(uuid).or_default();
    intervals.push((gno, gno));
    merge_intervals(intervals);
    format_gtid_interval_map(&parsed)
}

// Used by the receiver and the standalone lookup comparison benchmark.
pub(crate) fn gtid_set_contains(set: &str, gtid: &str) -> bool {
    let Some((uuid, gno)) = parse_single_gtid(gtid) else {
        return false;
    };
    set.split(',').any(|entry| {
        let mut parts = entry.trim().split(':');
        parts
            .next()
            .is_some_and(|id| id.eq_ignore_ascii_case(&uuid)) && parts.any(|part| {
            let (lo, hi) = part.split_once('-').unwrap_or((part, part));
            matches!((lo.parse::<u64>(),hi.parse::<u64>()),(Ok(lo),Ok(hi)) if lo<=gno && gno<=hi)
        })
    })
}

pub(crate) fn parse_single_gtid(gtid: &str) -> Option<(String, u64)> {
    let mut parts = gtid.trim().split(':');
    let uuid = parts.next()?.to_ascii_lowercase();
    let gno = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((uuid, gno))
}

pub(crate) fn parse_gtid_interval_map(set: &str) -> IntervalMap {
    let mut out = IntervalMap::new();
    for sid in set
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let mut parts = sid.split(':');
        let Some(uuid) = parts.next() else {
            continue;
        };
        let intervals = out.entry(uuid.to_ascii_lowercase()).or_default();
        for part in parts {
            if let Some((lo, hi)) = part.split_once('-') {
                if let (Ok(lo), Ok(hi)) = (lo.parse::<u64>(), hi.parse::<u64>()) {
                    intervals.push((lo, hi));
                }
            } else if let Ok(gno) = part.parse::<u64>() {
                intervals.push((gno, gno));
            }
        }
        merge_intervals(intervals);
    }
    out
}

pub(crate) fn merge_intervals(intervals: &mut Vec<(u64, u64)>) {
    intervals.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals.drain(..) {
        if let Some((_, last_hi)) = merged.last_mut() {
            if lo <= last_hi.saturating_add(1) {
                *last_hi = (*last_hi).max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }
    *intervals = merged;
}

pub(crate) fn format_gtid_interval_map(map: &IntervalMap) -> String {
    // Fragmented histories can have tens of thousands of intervals. Format
    // directly into the result instead of allocating a String per interval.
    let mut out = String::new();
    for (uuid, intervals) in map {
        if intervals.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(uuid);
        for (lo, hi) in intervals {
            write!(out, ":{lo}").unwrap();
            if lo != hi {
                write!(out, "-{hi}").unwrap();
            }
        }
    }
    out
}

/// Build both exported sets from the same input histories. Receiver GTIDs
/// absent from the local binlog are unavailable to downstream replicas.
/// Compute that difference before adding receiver or imported transactions.
pub(crate) fn snapshot_sets(
    local: &str,
    purged: &str,
    replicated: &str,
    imported: &str,
) -> (String, String) {
    fn include(target: &mut IntervalMap, source: &IntervalMap) {
        for (sid, ranges) in source {
            let existing = target.entry(sid.clone()).or_default();
            if existing == ranges {
                continue;
            }
            existing.extend_from_slice(ranges);
            merge_intervals(existing);
        }
    }

    let mut executed = parse_gtid_interval_map(local);
    let mut unavailable = parse_gtid_interval_map(purged);
    let received = parse_gtid_interval_map(replicated);
    let mut missing = received.clone();
    subtract_intervals(&mut missing, &executed);
    include(&mut unavailable, &missing);
    include(&mut executed, &received);
    let imported = parse_gtid_interval_map(imported);
    include(&mut executed, &imported);
    include(&mut unavailable, &imported);
    (
        format_gtid_interval_map(&executed),
        format_gtid_interval_map(&unavailable),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gtid_difference_and_coverage_match_bit_sets() {
        let sets: Vec<_> = (0..64)
            .map(|bits| {
                let mut set = GtidSet::default();
                for i in [4, 1, 3, 6, 2, 5] {
                    if bits & (1 << (i - 1)) != 0 {
                        set.insert(&format!("a:{i}"));
                    }
                }
                set.render()
            })
            .collect();
        for (i, left) in sets.iter().enumerate() {
            let have = GtidSet::parse(left);
            for (j, right) in sets.iter().enumerate() {
                assert_eq!(subtract(left, right), sets[i & !j]);
                assert_eq!(have.covers(right), j & !i == 0);
            }
        }
        assert_eq!(subtract("a:1-3:7-9,b:1-5", "a:2-7,c:1-10"), "a:1:8-9,b:1-5");
    }

    #[test]
    fn gtid_snapshot_matches_independent_union_and_difference() {
        let sets = [
            "",
            "a:1-7:12:16-21",
            "b:1:5,a:3-10:14-17",
            "a:2-4:7:10:16:9223372036854775806,c:1",
        ];
        for local in sets {
            for purged in sets {
                for replicated in sets {
                    for imported in sets {
                        assert_eq!(
                            snapshot_sets(local, purged, replicated, imported),
                            (
                                union(&union(local, replicated), imported),
                                union(&union(purged, imported), &subtract(replicated, local))
                            ),
                            "{local} / {purged} / {replicated} / {imported}"
                        );
                    }
                }
            }
        }
        let fragmented = (0..27_198).fold(String::from("a"), |mut out, i| {
            write!(out, ":{}-{}", 3 * i + 1, 3 * i + 2).unwrap();
            out
        });
        let (executed, purged) = snapshot_sets("a:1-81594", "", &fragmented, "");
        assert_eq!(executed, "a:1-81594");
        assert!(purged.is_empty());
        assert_eq!(
            snapshot_sets("", "", &fragmented, ""),
            (fragmented.clone(), fragmented)
        );
    }

    #[test]
    fn interval_normalization_and_append_are_shared_by_source_and_receiver() {
        let set = "B:9:1-3:4-8,A:3:1-2";
        assert_eq!(
            format_gtid_interval_map(&parse_gtid_interval_map(set)),
            "a:1-3,b:1-9"
        );
        assert_eq!(append_gtid(set, "A:4"), "a:1-4,b:1-9");
        assert!(gtid_set_contains(set, "B:5"));
        assert!(!gtid_set_contains(set, "B:10"));
        let max = u64::MAX;
        let mut intervals = vec![(max, max), (max - 1, max - 1)];
        merge_intervals(&mut intervals);
        assert_eq!(intervals, [(max - 1, max)]);
    }
}

/// Imported history is WAL-backed even when the binlog source is disabled.
#[derive(Debug, Default)]
pub(crate) struct ImportedGtidState {
    pub(crate) mutation: parking_lot::Mutex<()>,
    value: parking_lot::RwLock<Option<(String, GtidSet)>>,
}

pub(crate) fn union(left: &str, right: &str) -> String {
    format_gtid_interval_map(&parse_gtid_interval_map(&format!("{left},{right}")))
}

pub(crate) fn intersects(left: &str, right: &str) -> bool {
    let right = parse_gtid_interval_map(right);
    parse_gtid_interval_map(left)
        .iter()
        .any(|(sid, intervals)| {
            right.get(sid).is_some_and(|other| {
                intervals
                    .iter()
                    .any(|(lo, hi)| other.iter().any(|(a, b)| lo <= b && a <= hi))
            })
        })
}

pub(crate) fn subtract(left: &str, right: &str) -> String {
    let right = parse_gtid_interval_map(right);
    let mut result = parse_gtid_interval_map(left);
    subtract_intervals(&mut result, &right);
    format_gtid_interval_map(&result)
}

fn subtract_intervals(result: &mut IntervalMap, right: &IntervalMap) {
    for (sid, intervals) in result.iter_mut() {
        let Some(remove) = right.get(sid) else {
            continue;
        };
        let mut keep = Vec::with_capacity(intervals.len());
        let mut cursor = 0;
        for &(mut lo, hi) in intervals.iter() {
            while cursor < remove.len() && remove[cursor].1 < lo {
                cursor += 1
            }
            let mut covered = false;
            while let Some(&(a, b)) = remove.get(cursor) {
                if a > hi {
                    break;
                }
                if a > lo {
                    keep.push((lo, a - 1))
                }
                if b >= hi {
                    covered = true;
                    break;
                }
                lo = b + 1;
                cursor += 1;
            }
            if !covered {
                keep.push((lo, hi))
            }
        }
        *intervals = keep;
    }
    result.retain(|_, ranges| !ranges.is_empty());
}

/// Validate the external GTID-set boundary; internal interval readers are lenient.
pub(crate) fn validate_set(text: &str) -> Result<String, crate::types::QueryError> {
    let malformed = || {
        crate::storage::error(
            crate::error::catalog::ER_MALFORMED_GTID_SET_SPECIFICATION,
            format!("Malformed GTID set specification '{text}'"),
        )
    };
    let mut set = BTreeMap::<String, Vec<(u64, u64)>>::new();
    for group in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let mut parts = group.split(':');
        let sid = parts.next().unwrap_or("").trim();
        if sid.len() != 36
            || !sid.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err(malformed());
        }
        for interval in parts {
            let (lo, hi) = interval.split_once('-').unwrap_or((interval, interval));
            let parse = |n: &str| -> Result<u64, crate::types::QueryError> {
                let n = n.trim();
                let digits = n.strip_prefix('+').unwrap_or(n);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(malformed());
                }
                digits
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1..=MAX_GNO).contains(n))
                    .ok_or_else(malformed)
            };
            let (lo, hi) = (parse(lo)?, parse(hi)?);
            // MySQL accepts a bare SID, empty comma groups and reversed
            // intervals; these contribute no transactions to the set.
            if lo <= hi {
                set.entry(sid.to_ascii_lowercase())
                    .or_default()
                    .push((lo, hi));
            }
        }
    }
    for intervals in set.values_mut() {
        merge_intervals(intervals);
    }
    Ok(format_gtid_interval_map(&set))
}

impl crate::storage::Database {
    pub(crate) fn imported_gtid_set(&self) -> Result<String, crate::types::QueryError> {
        if let Some(value) = self.imported_gtids.value.read().as_ref() {
            return Ok(value.0.clone());
        }
        let mut cached = self.imported_gtids.value.write();
        if cached.is_none() {
            let value = validate_set(
                &self
                    .replication_property("mysql-imported-gtids")?
                    .unwrap_or_default(),
            )?;
            *cached = Some((value.clone(), GtidSet::parse(&value)));
        }
        Ok(cached.as_ref().unwrap().0.clone())
    }

    pub(crate) fn imported_gtid_contains(
        &self,
        gtid: &str,
    ) -> Result<bool, crate::types::QueryError> {
        let cached = self.imported_gtids.value.read();
        if let Some((_, set)) = cached.as_ref() {
            return Ok(set.contains(gtid));
        }
        drop(cached);
        self.imported_gtid_set()?;
        Ok(self
            .imported_gtids
            .value
            .read()
            .as_ref()
            .unwrap()
            .1
            .contains(gtid))
    }

    pub(crate) fn invalidate_imported_gtids(&self) {
        *self.imported_gtids.value.write() = None;
    }

    pub(crate) fn persist_imported_gtids(
        &self,
        value: &str,
    ) -> Result<(), crate::types::QueryError> {
        self.set_replication_property("mysql-imported-gtids", Some(value))?;
        *self.imported_gtids.value.write() = Some((value.to_owned(), GtidSet::parse(value)));
        Ok(())
    }
}
