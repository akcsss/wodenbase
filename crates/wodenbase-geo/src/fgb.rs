//! FlatGeobuf v3 XY records. The database owns column binding and SQL
//! coercions. All offsets in the packed tree are relative to feature data.
use crate::{Coord, Geom, Mbr};
use flatbuffers::{FlatBufferBuilder, WIPOffset};
use flatgeobuf as fb;
use flatgeobuf::packed_r_tree::{calc_extent, hilbert_sort, NodeItem, PackedRTree};
pub use flatgeobuf::ColumnType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteError {
    TooLarge,
    Unsupported,
    Cancelled,
    Index,
}

#[derive(Clone, PartialEq)]
pub struct Layer {
    pub indexed: bool,
    pub columns: Vec<(String, ColumnType)>,
}

#[derive(Clone)]
pub struct Record {
    bytes: Vec<u8>,
    bounds: Option<Mbr>,
}
impl Record {
    pub fn storage(&self) -> usize {
        self.bytes.capacity()
    }
}

// Keep the FlatBuffers signed offset ceiling out of the builder's
// assertion paths. Reserve space for alignment, vector lengths and tables.
fn room(b: &FlatBufferBuilder<'_>, bytes: usize, limit: usize) -> Result<(), WriteError> {
    if b.unfinished_data().len().saturating_add(bytes)
        > limit.min(flatbuffers::FLATBUFFERS_MAX_BUFFER_SIZE - 256)
    {
        return Err(WriteError::TooLarge);
    }
    Ok(())
}

fn lines<'a, 'c>(
    b: &mut FlatBufferBuilder<'a>,
    kind: fb::GeometryType,
    lines: impl Iterator<Item = &'c [Coord]>,
    limit: usize,
) -> Result<WIPOffset<fb::Geometry<'a>>, WriteError> {
    let mut xy = Vec::new();
    let mut ends = Vec::new();
    for line in lines {
        if line.is_empty() {
            return Err(WriteError::Unsupported);
        }
        room(
            b,
            (xy.len() / 2 + line.len())
                .saturating_mul(16)
                .saturating_add(ends.len() * 4),
            limit,
        )?;
        for p in line {
            xy.extend_from_slice(&[p.x, p.y]);
        }
        ends.push((xy.len() / 2) as u32);
    }
    if xy.is_empty() {
        return Err(WriteError::Unsupported);
    }
    let args = fb::GeometryArgs {
        type_: kind,
        ends: (ends.len() > 1).then(|| b.create_vector(&ends)),
        xy: Some(b.create_vector(&xy)),
        ..Default::default()
    };
    Ok(fb::Geometry::create(b, &args))
}

fn shape<'a>(
    b: &mut FlatBufferBuilder<'a>,
    geom: &Geom,
    depth: usize,
    limit: usize,
) -> Result<WIPOffset<fb::Geometry<'a>>, WriteError> {
    if depth > 48 || geom.is_empty() {
        return Err(WriteError::Unsupported);
    }
    let kind = fb::GeometryType(geom.type_code() as u8);
    let mut parts = Vec::new();
    match geom {
        Geom::Point(p) => return lines(b, kind, std::iter::once(std::slice::from_ref(p)), limit),
        Geom::LineString(v) | Geom::MultiPoint(v) => {
            return lines(b, kind, std::iter::once(v.as_slice()), limit)
        }
        Geom::Polygon(rings) | Geom::MultiLineString(rings) => {
            return lines(b, kind, rings.iter().map(Vec::as_slice), limit)
        }
        Geom::MultiPolygon(polys) => {
            for polygon in polys {
                parts.push(lines(
                    b,
                    fb::GeometryType::Polygon,
                    polygon.iter().map(Vec::as_slice),
                    limit,
                )?);
            }
        }
        Geom::GeometryCollection(items) => {
            for part in items {
                parts.push(shape(b, part, depth + 1, limit)?);
            }
        }
    }
    room(b, parts.len() * 4, limit)?;
    let args = fb::GeometryArgs {
        type_: kind,
        parts: Some(b.create_vector(&parts)),
        ..Default::default()
    };
    Ok(fb::Geometry::create(b, &args))
}

pub fn record(geom: Option<&Geom>, properties: &[u8], limit: usize) -> Result<Record, WriteError> {
    if properties.len() > limit {
        return Err(WriteError::TooLarge);
    }
    let mut b = FlatBufferBuilder::new();
    let bounds = geom.and_then(Geom::mbr);
    let geometry = match geom {
        Some(g) if bounds.is_some() => Some(shape(&mut b, g, 0, limit - properties.len())?),
        _ => None,
    };
    room(&b, properties.len(), limit)?;
    let properties = (!properties.is_empty()).then(|| b.create_vector(properties));
    let root = fb::Feature::create(
        &mut b,
        &fb::FeatureArgs {
            geometry,
            properties,
            ..Default::default()
        },
    );
    fb::finish_size_prefixed_feature_buffer(&mut b, root);
    let data = b.finished_data();
    if data.len() > limit {
        return Err(WriteError::TooLarge);
    }
    Ok(Record {
        bytes: data.to_vec(),
        bounds,
    })
}

impl Layer {
    fn header(
        &self,
        count: usize,
        kind: u32,
        srid: u32,
        extent: Option<Mbr>,
    ) -> Result<Vec<u8>, WriteError> {
        let mut b = FlatBufferBuilder::new();
        let mut fields = Vec::with_capacity(self.columns.len());
        for (name, ty) in &self.columns {
            room(&b, name.len(), 10 * 1024 * 1024)?;
            let name = Some(b.create_string(name));
            fields.push(fb::Column::create(
                &mut b,
                &fb::ColumnArgs {
                    name,
                    type_: *ty,
                    ..Default::default()
                },
            ));
        }
        let columns = (!fields.is_empty()).then(|| b.create_vector(&fields));
        let crs = if srid != 0 {
            let code = i32::try_from(srid).map_err(|_| WriteError::Unsupported)?;
            Some(fb::Crs::create(
                &mut b,
                &fb::CrsArgs {
                    code,
                    ..Default::default()
                },
            ))
        } else {
            None
        };
        let envelope = extent.map(|m| b.create_vector(&[m.minx, m.miny, m.maxx, m.maxy]));
        let header = fb::Header::create(
            &mut b,
            &fb::HeaderArgs {
                envelope,
                geometry_type: fb::GeometryType(kind as u8),
                columns,
                features_count: count as u64,
                index_node_size: if self.indexed {
                    PackedRTree::DEFAULT_NODE_SIZE
                } else {
                    0
                },
                crs,
                ..Default::default()
            },
        );
        fb::finish_size_prefixed_header_buffer(&mut b, header);
        if b.finished_data().len() > 10 * 1024 * 1024 {
            return Err(WriteError::TooLarge);
        }
        Ok(b.finished_data().to_vec())
    }

    /// Empty geometry has no finite spatial key. Use an empty rectangle
    /// for its leaf so it remains readable by ordinal and never prunes a hit.
    pub fn encode(
        &self,
        kind: u32,
        srid: u32,
        features: &[&Record],
        limit: usize,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Vec<u8>, WriteError> {
        if features.is_empty() || kind > 7 {
            return Err(WriteError::Unsupported);
        }
        let count = features.len();
        let mut total = 8usize;
        let mut extent: Option<Mbr> = None;
        let mut nodes = Vec::with_capacity(if self.indexed { count } else { 0 });
        for (i, record) in features.iter().enumerate() {
            if i % 256 == 0 && cancelled() {
                return Err(WriteError::Cancelled);
            }
            total = total
                .checked_add(record.bytes.len())
                .ok_or(WriteError::TooLarge)?;
            if let Some(m) = record.bounds {
                extent = Some(extent.map_or(m, |prev| prev.union(&m)));
            }
            if self.indexed {
                let mut item = record.bounds.map_or_else(
                    || NodeItem::create(0),
                    |m| NodeItem::bounds(m.minx, m.miny, m.maxx, m.maxy),
                );
                item.offset = i as u64;
                nodes.push(item);
            }
        }
        let header = self.header(count, kind, srid, extent)?;
        let index_size = if self.indexed {
            PackedRTree::index_size(count, PackedRTree::DEFAULT_NODE_SIZE)
        } else {
            0
        };
        total = total
            .checked_add(header.len())
            .and_then(|n| n.checked_add(index_size))
            .ok_or(WriteError::TooLarge)?;
        if total > limit {
            return Err(WriteError::TooLarge);
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"fgb\x03fgb\x01");
        out.extend_from_slice(&header);
        if self.indexed {
            let extent = calc_extent(&nodes);
            hilbert_sort(&mut nodes, &extent);
            if cancelled() {
                return Err(WriteError::Cancelled);
            }
            // Save the permutation before replacing ordinals by byte offsets.
            let mut sorted = Vec::with_capacity(count);
            let mut offset = 0u64;
            for node in &mut nodes {
                let feature = features[node.offset as usize];
                node.offset = offset;
                offset += feature.bytes.len() as u64;
                sorted.push(feature);
            }
            let tree = PackedRTree::build(&nodes, &extent, PackedRTree::DEFAULT_NODE_SIZE)
                .map_err(|_| WriteError::Index)?;
            tree.stream_write(&mut out).map_err(|_| WriteError::Index)?;
            for (i, feature) in sorted.iter().enumerate() {
                if i % 256 == 0 && cancelled() {
                    return Err(WriteError::Cancelled);
                }
                out.extend_from_slice(&feature.bytes);
            }
        } else {
            for (i, feature) in features.iter().enumerate() {
                if i % 256 == 0 && cancelled() {
                    return Err(WriteError::Cancelled);
                }
                out.extend_from_slice(&feature.bytes);
            }
        }
        if out.len() != total {
            return Err(WriteError::Index);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fb::{FallibleStreamingIterator, FgbReader};
    use std::io::Cursor;

    #[test]
    fn flatgeobuf_multi_level_index_and_range_boundaries() {
        for count in [1, 16, 17, 256, 257, 4097] {
            let rows: Vec<_> = (0..count)
                .map(|i| {
                    record(
                        Some(&Geom::Point(Coord {
                            x: i as f64,
                            y: 1.0,
                        })),
                        &[],
                        4096,
                    )
                    .unwrap()
                })
                .collect();
            let refs: Vec<_> = rows.iter().collect();
            for indexed in [false, true] {
                let layer = Layer {
                    indexed,
                    columns: vec![],
                };
                let file = layer.encode(1, 3857, &refs, 1 << 22, || false).unwrap();
                let reader = FgbReader::open(Cursor::new(&file)).unwrap();
                let h = reader.header();
                assert_eq!(h.geometry_type(), fb::GeometryType::Point);
                assert_eq!(h.crs().unwrap().code(), 3857);
                assert_eq!(h.features_count(), count as u64);
                assert_eq!(h.index_node_size(), if indexed { 16 } else { 0 });
                let mut all = reader.select_all().unwrap();
                let mut points = Vec::new();
                while let Some(feature) = all.next().unwrap() {
                    points.push(feature.geometry().unwrap().xy().unwrap().get(0) as usize);
                }
                if indexed {
                    points.sort_unstable();
                }
                assert_eq!(points, (0..count).collect::<Vec<_>>());
                if indexed {
                    let mut subset = FgbReader::open(Cursor::new(&file))
                        .unwrap()
                        .select_bbox(0., 1., 16., 1.)
                        .unwrap();
                    let mut hits = Vec::new();
                    while let Some(feature) = subset.next().unwrap() {
                        hits.push(feature.geometry().unwrap().xy().unwrap().get(0) as usize);
                    }
                    hits.sort_unstable();
                    assert_eq!(hits, (0..count.min(17)).collect::<Vec<_>>());
                }
                assert_eq!(
                    layer
                        .encode(1, 3857, &refs, file.len() - 1, || false)
                        .unwrap_err(),
                    WriteError::TooLarge
                );
                assert_eq!(
                    layer
                        .encode(1, 3857, &refs, file.len(), || true)
                        .unwrap_err(),
                    WriteError::Cancelled
                );
            }
        }
    }
}

mod read;
pub use read::{Attribute, Feature, Reader};
