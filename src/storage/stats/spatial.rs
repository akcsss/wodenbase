//! Bounded XY samples for ANALYZE. Persisted scalar histograms keep their
//! original encoding. Large geometry payloads never enter the XY reservoir.
use super::*;
use crate::engine::geo::{sql, Mbr};
use crate::types::QueryError;

const LIMIT: usize = 4096;

struct Entry(u64, Mbr);
impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

pub(super) struct Sample {
    items: BinaryHeap<Entry>,
    _memory: ControlledMemoryCharge,
}

impl Sample {
    fn new() -> Result<Self, QueryError> {
        let memory = ControlledMemoryCharge::try_new(
            ControlledMemoryCategory::PartitionStats,
            LIMIT * std::mem::size_of::<Entry>() + std::mem::size_of::<Self>(),
        )?;
        Ok(Self {
            items: BinaryHeap::with_capacity(LIMIT),
            _memory: memory,
        })
    }
    fn add(&mut self, entry: Entry) {
        if self.items.len() < LIMIT {
            self.items.push(entry)
        } else if let Some(mut top) = self.items.peek_mut() {
            if entry.0 < top.0 {
                *top = entry;
            }
        }
    }
}

impl ColumnStatsBuilder {
    pub(super) fn record_spatial(&mut self, value: &Value, hash: u64, page: u32) {
        if !matches!(value, Value::Geometry(_)) {
            return;
        }
        let priority = splitmix64(hash ^ splitmix64(self.non_null_count ^ (u64::from(page) << 32)));
        let sample = self
            .spatial
            .get_or_insert_with(|| Sample::new().map(Box::new));
        let Ok(builder) = sample else { return };
        if builder.items.len() == LIMIT && builder.items.peek().is_some_and(|e| e.0 <= priority) {
            return;
        }
        match sql::sample_bounds(value) {
            Ok(Some(m)) => builder.add(Entry(priority, m)),
            Ok(None) => {}
            Err(err) => *sample = Err(err),
        }
    }

    pub(super) fn merge_spatial(&mut self, other: Option<Result<Box<Sample>, QueryError>>) {
        let Some(other) = other else { return };
        match (&mut self.spatial, other) {
            (Some(Ok(current)), Ok(part)) => {
                for e in part.items {
                    current.add(e);
                }
            }
            (Some(Err(_)), _) => {}
            (_, value) => self.spatial = Some(value),
        }
    }

    pub(crate) fn finish_spatial(&mut self) -> Result<Option<Mbr>, QueryError> {
        let Some(sample) = self.spatial.take().transpose()? else {
            return Ok(None);
        };
        Ok(estimate(sample.items.iter().map(|e| (e.1, 1))))
    }
}

// A persisted scalar histogram contains ordered endpoints rather than a
// spatial sample. Use their bucket populations when the live XY summary has
// been evicted. Complete frequencies take precedence on small domains.
impl TableStats {
    pub(crate) fn estimated_xy(&self, name: &str) -> Result<Option<Mbr>, QueryError> {
        let Some(stats) = self.columns.get(name) else {
            return Ok(None);
        };
        if let Some(bounds) = self.spatial_extents.get(name) {
            return Ok(Some(*bounds));
        }
        let count = if stats.frequency.complete {
            stats.top_values.len()
        } else {
            stats.histogram.len() + 2
        };
        let _memory = ControlledMemoryCharge::try_new(
            ControlledMemoryCategory::StorageScratch,
            count.saturating_mul(std::mem::size_of::<(Mbr, u64)>()),
        )?;
        let mut samples = Vec::with_capacity(count);
        let mut push = |v: &Value, n: u64| -> Result<(), QueryError> {
            if n > 0 && matches!(v, Value::Geometry(_)) {
                if let Some(m) = sql::sample_bounds(v)? {
                    samples.push((m, n));
                }
            }
            Ok(())
        };
        if stats.frequency.complete {
            for item in &stats.top_values {
                push(&item.value, item.count)?;
            }
        } else if !stats.histogram.is_empty() {
            let mut previous = 0;
            for bucket in &stats.histogram {
                push(
                    &bucket.upper,
                    bucket.cumulative_count.saturating_sub(previous),
                )?;
                previous = bucket.cumulative_count;
            }
            for v in stats.min.iter().chain(stats.max.iter()) {
                push(v, 1)?;
            }
        }
        Ok(estimate(samples.into_iter()))
    }
}

// PostGIS 3.7 uses the population spread of each of the four faces, skips
// boxes entirely outside the 3.25-sigma window and pads each axis by 1%.
fn estimate(samples: impl Iterator<Item = (Mbr, u64)> + Clone) -> Option<Mbr> {
    let mut average = [0.0; 4];
    let mut spread = [0.0; 4];
    let mut total = 0.0;
    for (m, n) in samples.clone() {
        let weight = n as f64;
        total += weight;
        for (i, x) in [m.minx, m.miny, m.maxx, m.maxy].into_iter().enumerate() {
            let delta = x - average[i];
            average[i] += delta * (weight / total);
            spread[i] += weight * delta * (x - average[i]);
        }
    }
    if total == 0.0 {
        return None;
    }
    let face = |i: usize, sign: f64| average[i] + sign * 3.25 * (spread[i] / total).max(0.0).sqrt();
    let window = Mbr::new(face(0, -1.), face(1, -1.), face(2, 1.), face(3, 1.));
    let mut bounds = samples
        .map(|(m, _)| m)
        .filter(|m| m.intersects(&window))
        .reduce(|a, b| a.union(&b))?;
    fn pad(low: &mut f64, high: &mut f64) {
        let width = f64::from((*high as f32) - (*low as f32));
        if (1e-9..=1e20).contains(&width) {
            *low = f64::from((*low - width * 0.005) as f32);
            *high = f64::from((*high + width * 0.005) as f32);
        }
    }
    pad(&mut bounds.minx, &mut bounds.maxx);
    pad(&mut bounds.miny, &mut bounds.maxy);
    Some(bounds)
}

#[test]
fn spatial_estimated_extent_sample_merge_and_tail() {
    let (mut left, mut right) = (ColumnStatsBuilder::new(), ColumnStatsBuilder::new());
    for (builder, offset) in [(&mut left, 0), (&mut right, 1)] {
        let mut part = Sample::new().unwrap();
        for i in (0..2 * LIMIT).rev() {
            let p = (2 * i + offset) as u64;
            let x = (p % 49) as f64;
            part.add(Entry(p, Mbr::new(x, 5., x, 5.)));
        }
        builder.spatial = Some(Ok(Box::new(part)));
    }
    left.merge(right);
    let sample = left.spatial.as_ref().unwrap().as_ref().unwrap();
    assert_eq!(sample.items.len(), LIMIT);
    assert_eq!(sample.items.peek().unwrap().0, LIMIT as u64 - 1);
    let bounds = left.finish_spatial().unwrap().unwrap();
    assert_eq!(
        (bounds.minx, bounds.maxx),
        (f64::from(-0.24f32), f64::from(48.24f32))
    );
    let outlier = estimate(
        (1..=48)
            .chain([100000])
            .map(|k| (Mbr::new(k as f64, 5., k as f64, 5.), 1)),
    )
    .unwrap();
    assert_eq!(outlier.minx, f64::from(0.765f32));
    assert_eq!(outlier.maxx, f64::from(48.235f32));
}
