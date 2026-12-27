//! Verified, bounded FlatGeobuf v3 reader. Never use file offsets to seek
//! into a feature. Walk the length prefixes and cross-check the packed tree.
use super::{fb, ColumnType as Ty};
use crate::{Coord, Geom, Geometry, Mbr};

type Result<T> = std::result::Result<T, &'static str>;
const TRUNCATED: &str = "truncated FlatGeobuf input";
const BAD_INDEX: &str = "invalid FlatGeobuf packed index";
const BAD_SHAPE: &str = "invalid FlatGeobuf geometry";

#[derive(Debug, PartialEq)]
pub enum Attribute<'a> {
    Signed(i64),
    Unsigned(u64),
    Real(f64),
    Text(&'a str),
    Bytes(&'a [u8]),
}

#[derive(Debug)]
pub struct Feature<'a> {
    pub id: i32,
    pub geometry: Option<Geometry>,
    pub attributes: Vec<Option<Attribute<'a>>>,
}

pub struct Reader {
    data: Vec<u8>,
    fields: Vec<(String, Ty)>,
    srid: u32,
    kind: u8,
    count: usize,
    leaves: Option<usize>,
    start: usize,
    cursor: usize,
    row: usize,
}

fn take<'a>(buf: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, tail) = buf.split_at_checked(n).ok_or(TRUNCATED)?;
    *buf = tail;
    Ok(head)
}
fn fixed<const N: usize>(buf: &mut &[u8]) -> Result<[u8; N]> {
    take(buf, N)?.try_into().map_err(|_| TRUNCATED)
}

fn block<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = u32::from_le_bytes(fixed(buf)?) as usize;
    take(buf, len)
}
fn verify_options(size: usize) -> flatbuffers::VerifierOptions {
    flatbuffers::VerifierOptions {
        max_depth: 56,
        max_tables: (size / 4).min(1_000_000),
        max_apparent_size: size.saturating_mul(8),
        ..Default::default()
    }
}
fn node(mut buf: &[u8]) -> Result<(Mbr, u64)> {
    let b = Mbr {
        minx: f64::from_le_bytes(fixed(&mut buf)?),
        miny: f64::from_le_bytes(fixed(&mut buf)?),
        maxx: f64::from_le_bytes(fixed(&mut buf)?),
        maxy: f64::from_le_bytes(fixed(&mut buf)?),
    };
    if [b.minx, b.miny, b.maxx, b.maxy].iter().any(|v| v.is_nan()) {
        return Err(BAD_INDEX);
    }
    Ok((b, u64::from_le_bytes(fixed(&mut buf)?)))
}
fn covers(b: Mbr, c: Mbr) -> bool {
    b.minx <= c.minx && b.miny <= c.miny && b.maxx >= c.maxx && b.maxy >= c.maxy
}

// Level lengths are computed only from a count bounded by actual file size.
fn index(
    data: &[u8],
    start: usize,
    count: usize,
    fanout: usize,
    mut check: impl FnMut() -> Result<()>,
) -> Result<(Option<usize>, usize)> {
    if fanout == 0 {
        return Ok((None, start));
    }
    if fanout < 2 || count == 0 || count > (data.len() - start) / 40 {
        return Err(BAD_INDEX);
    }
    let mut levels = vec![count];
    let mut n = count;
    loop {
        n = n.div_ceil(fanout);
        levels.push(n);
        if n == 1 {
            break;
        }
    }
    let total = levels.iter().sum::<usize>();
    if total > (data.len() - start) / 40 {
        return Err(BAD_INDEX);
    }
    let entry = |i: usize| node(&data[start + i * 40..]);
    let mut first = 0;
    for pair in levels.windows(2).rev() {
        let children = first + pair[1];
        for i in 0..pair[1] {
            let (parent, offset) = entry(first + i)?;
            if offset != (children + i * fanout) as u64 {
                return Err(BAD_INDEX);
            }
            for j in i * fanout..((i + 1) * fanout).min(pair[0]) {
                if j % 1024 == 0 {
                    check()?;
                }
                if !covers(parent, entry(children + j)?.0) {
                    return Err(BAD_INDEX);
                }
            }
        }
        first = children;
    }
    Ok((Some(start + first * 40), start + total * 40))
}

impl Reader {
    pub fn open(data: Vec<u8>, check: impl FnMut() -> Result<()>) -> Result<Self> {
        let mut buf = data.as_slice();
        if take(&mut buf, 7)? != b"fgb\x03fgb" {
            return Err("invalid FlatGeobuf magic or unsupported major version");
        }
        take(&mut buf, 1)?; // Patch revisions share the v3 layout.
        let raw = block(&mut buf)?;
        if raw.len() > 10 * 1024 * 1024 {
            return Err("oversized FlatGeobuf header");
        }
        let h = fb::size_prefixed_root_as_header_with_opts(
            &verify_options(raw.len()),
            &data[8..12 + raw.len()],
        )
        .map_err(|_| "invalid FlatGeobuf header")?;
        let kind = h.geometry_type().0;
        if h.has_z() || h.has_m() || h.has_t() || h.has_tm() || kind > 7 {
            return Err("only XY geometry types 1 to 7 are supported");
        }
        let mut fields = Vec::new();
        if let Some(cols) = h.columns() {
            if cols.len() > u16::MAX as usize {
                return Err("too many FlatGeobuf columns");
            }
            for col in cols {
                if col.type_().0 > Ty::Binary.0
                    || col.name().is_empty()
                    || col.name().contains('\0')
                    || col.name().len() > 256
                {
                    return Err("invalid FlatGeobuf column name or type");
                }
                fields.push((col.name().to_owned(), col.type_()));
            }
        }
        let srid = if let Some(crs) = h.crs() {
            if crs
                .org()
                .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("EPSG"))
                || crs.code() < 0
                || (crs.code() == 0
                    && (crs.wkt().is_some_and(|s| !s.is_empty())
                        || crs.code_string().is_some_and(|s| !s.is_empty())))
            {
                return Err("unsupported FlatGeobuf coordinate reference system");
            }
            crs.code() as u32
        } else {
            0
        };
        let count = usize::try_from(h.features_count()).map_err(|_| TRUNCATED)?;
        if count > i32::MAX as usize || count > buf.len() / 4 {
            return Err("invalid FlatGeobuf feature count");
        }
        let (leaves, start) = index(
            &data,
            data.len() - buf.len(),
            count,
            h.index_node_size() as usize,
            check,
        )?;
        Ok(Self {
            data,
            fields,
            srid,
            kind,
            count,
            leaves,
            start,
            cursor: start,
            row: 0,
        })
    }

    pub fn columns(&self) -> &[(String, Ty)] {
        &self.fields
    }
    pub fn srid(&self) -> u32 {
        self.srid
    }
    pub fn next_size(&self) -> Result<usize> {
        let mut buf = &self.data[self.cursor..];
        if buf.is_empty() {
            return Ok(0);
        }
        Ok(block(&mut buf)?.len())
    }
    pub fn read(&mut self) -> Result<Option<Feature<'_>>> {
        let mut buf = &self.data[self.cursor..];
        if buf.is_empty() {
            if self.count != 0 && self.row != self.count {
                return Err(TRUNCATED);
            }
            return Ok(None);
        }
        if self.count != 0 && self.row >= self.count {
            return Err("trailing FlatGeobuf data");
        }
        let raw = block(&mut buf)?;
        let f = fb::size_prefixed_root_as_feature_with_opts(
            &verify_options(raw.len()),
            &self.data[self.cursor..self.cursor + 4 + raw.len()],
        )
        .map_err(|_| "invalid FlatGeobuf feature")?;
        if f.columns().is_some_and(|v| !v.is_empty()) {
            return Err("per-feature schemas are unsupported");
        }
        let geometry = f
            .geometry()
            .map(|g| shape(g, self.kind, 0).map(|g| Geometry::new(self.srid, g)))
            .transpose()?;
        if let Some(leaf) = self.leaves {
            let (bounds, offset) = node(&self.data[leaf + self.row * 40..])?;
            if offset != (self.cursor - self.start) as u64
                || geometry
                    .as_ref()
                    .and_then(|g| g.geom.mbr())
                    .is_some_and(|m| !covers(bounds, m))
            {
                return Err(BAD_INDEX);
            }
        }
        let attributes = properties(
            f.properties().map(|v| v.bytes()).unwrap_or_default(),
            &self.fields,
        )?;
        let id = i32::try_from(self.row).map_err(|_| "too many FlatGeobuf features")?;
        self.row += 1;
        self.cursor = self.data.len() - buf.len();
        Ok(Some(Feature {
            id,
            geometry,
            attributes,
        }))
    }
}
fn properties<'a>(
    mut data: &'a [u8],
    fields: &[(String, Ty)],
) -> Result<Vec<Option<Attribute<'a>>>> {
    use Attribute::*;
    let mut out: Vec<_> = (0..fields.len()).map(|_| None).collect();
    while !data.is_empty() {
        let i = u16::from_le_bytes(fixed(&mut data)?) as usize;
        if i >= fields.len() || out[i].is_some() {
            return Err("invalid or duplicate FlatGeobuf property index");
        }
        let val = match fields[i].1 {
            Ty::Bool => match take(&mut data, 1)?[0] {
                v @ 0..=1 => Signed(v.into()),
                _ => return Err("invalid boolean"),
            },
            Ty::Byte => Signed(i8::from_le_bytes(fixed(&mut data)?) as i64),
            Ty::UByte => Unsigned(u8::from_le_bytes(fixed(&mut data)?) as u64),
            Ty::Short => Signed(i16::from_le_bytes(fixed(&mut data)?) as i64),
            Ty::UShort => Unsigned(u16::from_le_bytes(fixed(&mut data)?) as u64),
            Ty::Int => Signed(i32::from_le_bytes(fixed(&mut data)?) as i64),
            Ty::UInt => Unsigned(u32::from_le_bytes(fixed(&mut data)?) as u64),
            Ty::Long => Signed(i64::from_le_bytes(fixed(&mut data)?)),
            Ty::ULong => Unsigned(u64::from_le_bytes(fixed(&mut data)?)),
            Ty::Float => Real(f32::from_le_bytes(fixed(&mut data)?) as f64),
            Ty::Double => Real(f64::from_le_bytes(fixed(&mut data)?)),
            Ty::String | Ty::Json | Ty::DateTime => {
                Text(std::str::from_utf8(block(&mut data)?).map_err(|_| "invalid UTF-8 property")?)
            }
            Ty::Binary => Bytes(block(&mut data)?),
            _ => return Err("unknown FlatGeobuf column type"),
        };
        if matches!(val,Real(v) if !v.is_finite()) {
            return Err("non-finite property");
        }
        out[i] = Some(val);
    }
    Ok(out)
}

fn shape(g: fb::Geometry<'_>, expected: u8, depth: usize) -> Result<Geom> {
    let kind = match (expected, g.type_().0) {
        (0, k @ 1..=7) => k,
        (k @ 1..=7, t) if t == 0 || t == k => k,
        _ => return Err(BAD_SHAPE),
    };
    if depth > 48 || g.z().is_some() || g.m().is_some() || g.t().is_some() || g.tm().is_some() {
        return Err(BAD_SHAPE);
    }
    let has_ends = g.ends().is_some_and(|v| !v.is_empty());
    if matches!(kind, 6 | 7) {
        if has_ends || g.xy().is_some_and(|v| !v.is_empty()) {
            return Err(BAD_SHAPE);
        }
        let mut polys = Vec::new();
        let mut items = Vec::new();
        if let Some(parts) = g.parts() {
            for part in parts {
                if kind == 6 {
                    let Geom::Polygon(poly) = shape(part, 3, depth + 1)? else {
                        return Err(BAD_SHAPE);
                    };
                    polys.push(poly);
                } else {
                    items.push(shape(part, 0, depth + 1)?);
                }
            }
        }
        return Ok(if kind == 6 {
            Geom::MultiPolygon(polys)
        } else {
            Geom::GeometryCollection(items)
        });
    }
    if g.parts().is_some_and(|v| !v.is_empty()) {
        return Err(BAD_SHAPE);
    }
    let xy = g.xy().ok_or(BAD_SHAPE)?;
    if xy.len() % 2 != 0 || xy.iter().any(|v| !v.is_finite()) {
        return Err(BAD_SHAPE);
    }
    let n = xy.len() / 2;
    let coords = |a, b| {
        (a..b)
            .map(|i| Coord {
                x: xy.get(i * 2),
                y: xy.get(i * 2 + 1),
            })
            .collect::<Vec<_>>()
    };
    match kind {
        1 if !has_ends && n == 1 => Ok(Geom::Point(Coord {
            x: xy.get(0),
            y: xy.get(1),
        })),
        2 if !has_ends && n != 1 => Ok(Geom::LineString(coords(0, n))),
        4 if !has_ends => Ok(Geom::MultiPoint(coords(0, n))),
        3 | 5 => {
            let mut lines = Vec::new();
            let mut prev = 0;
            let mut push = |end: usize| -> Result<()> {
                if end <= prev || end > n || end - prev < 2 {
                    return Err(BAD_SHAPE);
                }
                let line = coords(prev, end);
                if kind == 3 && (line.len() < 4 || line.first() != line.last()) {
                    return Err(BAD_SHAPE);
                }
                lines.push(line);
                prev = end;
                Ok(())
            };
            if let Some(ends) = g.ends().filter(|v| !v.is_empty()) {
                for end in ends {
                    push(end as usize)?;
                }
            } else if n > 0 {
                push(n)?;
            }
            if prev != n {
                return Err(BAD_SHAPE);
            }
            Ok(if kind == 3 {
                Geom::Polygon(lines)
            } else {
                Geom::MultiLineString(lines)
            })
        }
        _ => Err(BAD_SHAPE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fgb::{record, Layer};
    fn fixture(indexed: bool) -> Vec<u8> {
        let layer = Layer {
            indexed,
            columns: vec![("n".into(), Ty::Short), ("text".into(), Ty::String)],
        };
        let g = Geom::Point(Coord { x: 11.25, y: -27.5 });
        let a = record(
            Some(&g),
            &[0, 0, 0xfe, 0xff, 1, 0, 2, 0, 0, 0, b'o', b'k'],
            4096,
        )
        .unwrap();
        let b = record(None, &[], 4096).unwrap();
        layer.encode(1, 4326, &[&a, &b], 4096, || false).unwrap()
    }
    fn consume(bytes: Vec<u8>) -> Result<usize> {
        let mut reader = Reader::open(bytes, || Ok(()))?;
        let mut count = 0;
        while reader.read()?.is_some() {
            count += 1;
        }
        Ok(count)
    }
    #[test]
    fn flatgeobuf_read_frame_boundaries_and_index_offsets() {
        for indexed in [false, true] {
            let mut data = fixture(indexed);
            let mut reader = Reader::open(data.clone(), || Ok(())).unwrap();
            assert_eq!(reader.srid(), 4326);
            assert_eq!(reader.columns()[1].0, "text");
            let mut hits = 0;
            for id in 0..2 {
                let f = reader.read().unwrap().unwrap();
                assert_eq!(f.id, id);
                if let Some(g) = f.geometry {
                    hits += 1;
                    assert_eq!(g.geom, Geom::Point(Coord { x: 11.25, y: -27.5 }));
                    assert_eq!(
                        f.attributes,
                        [Some(Attribute::Signed(-2)), Some(Attribute::Text("ok"))]
                    );
                } else {
                    assert_eq!(f.attributes, [None, None]);
                }
            }
            assert!(reader.read().unwrap().is_none());
            assert_eq!(hits, 1);
            for n in 0..data.len() {
                assert!(consume(data[..n].to_vec()).is_err(), "{n}");
            }
            data[7] = 8;
            assert_eq!(consume(data.clone()), Ok(2));
            data[3] = 4;
            assert!(consume(data.clone()).is_err());
            data[3] = 3;
            if let Some(leaf) = reader.leaves {
                for off in [leaf - 8, leaf + 32, leaf + 72] {
                    data[off] ^= 1;
                    assert_eq!(consume(data.clone()), Err(BAD_INDEX));
                    data[off] ^= 1;
                }
            }
            data.push(0);
            assert!(consume(data).is_err());
        }
    }
    #[test]
    fn flatgeobuf_rejects_bad_properties_and_shapes() {
        let fields = [("a".into(), Ty::String), ("b".into(), Ty::Bool)];
        for b in [
            &[1u8][..],
            &[1, 0, 2],
            &[2, 0, 1],
            &[1, 0, 0, 1, 0, 1],
            &[0, 0, 1, 0, 0, 0, 255],
            &[0, 0, 255, 255, 255, 255],
        ] {
            assert!(properties(b, &fields).is_err());
        }
        for geom in [
            Geom::Point(Coord { x: f64::NAN, y: 1. }),
            Geom::LineString(vec![Coord { x: 0., y: 1. }]),
            Geom::Polygon(vec![vec![
                Coord { x: 1., y: 1. },
                Coord { x: 2., y: 2. },
                Coord { x: 3., y: 3. },
                Coord { x: 4., y: 4. },
            ]]),
        ] {
            let a = record(Some(&geom), &[], 4096).unwrap();
            let layer = Layer {
                indexed: false,
                columns: vec![],
            };
            let file = layer
                .encode(geom.type_code(), 0, &[&a], 4096, || false)
                .unwrap();
            assert_eq!(consume(file), Err(BAD_SHAPE));
        }
    }
}
