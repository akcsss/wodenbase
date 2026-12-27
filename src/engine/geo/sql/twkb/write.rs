use super::*;

// The last transmitted coordinate is shared by rings and homogeneous
// multi-geometries. Only a new TWKB header starts a fresh delta stream.
#[derive(Default)]
struct State {
    last: [i64; 2],
    bounds: Option<[[i64; 2]; 2]>,
}

impl State {
    fn include(&mut self, xy: [i64; 2]) {
        let bounds = self.bounds.get_or_insert([xy, xy]);
        for (axis, n) in xy.into_iter().enumerate() {
            bounds[0][axis] = bounds[0][axis].min(n);
            bounds[1][axis] = bounds[1][axis].max(n);
        }
    }
}

struct Writer<'a> {
    out: Vec<u8>,
    budget: &'a mut ScopedCharge,
    limit: usize,
    scale: f64,
    precision: u8,
    flags: u8,
}

pub(super) fn encode(
    g: &Geom,
    ids: &[i64],
    precision: i32,
    flags: u8,
    limit: usize,
    budget: &mut ScopedCharge,
) -> Result<Vec<u8>, QueryError> {
    let mut w = Writer {
        out: Vec::new(),
        budget,
        limit,
        scale: 10f64.powi(precision),
        precision: (zigzag(i64::from(precision)) as u8) << 4,
        flags,
    };
    w.geometry(g, ids)?;
    Ok(w.out)
}

fn overflow() -> QueryError {
    geo_err(
        ER_DATA_OUT_OF_RANGE,
        "ST_AsTWKB coordinate, delta or range overflows a signed 64-bit integer",
    )
}

fn var(mut n: u64, buf: &mut [u8]) -> usize {
    let mut i = 0;
    while n >= 128 {
        buf[i] = 128 | n as u8;
        n >>= 7;
        i += 1;
    }
    buf[i] = n as u8;
    i + 1
}

impl Writer<'_> {
    fn reserve(&mut self, extra: usize) -> Result<(), QueryError> {
        let need = self
            .out
            .len()
            .checked_add(extra)
            .filter(|n| *n <= self.limit)
            .ok_or_else(too_large)?;
        if need > self.out.capacity() {
            let capacity = need
                .max(self.out.capacity().saturating_mul(2))
                .max(64)
                .min(self.limit);
            self.budget
                .add_non_spillable(capacity - self.out.capacity())?;
            self.out
                .try_reserve_exact(capacity - self.out.len())
                .map_err(|_| too_large())?;
        }
        Ok(())
    }
    fn put(&mut self, n: u64) -> Result<(), QueryError> {
        let mut bytes = [0; 10];
        let len = var(n, &mut bytes);
        self.reserve(len)?;
        self.out.extend_from_slice(&bytes[..len]);
        Ok(())
    }
    // Fill counts, sizes and boxes once their encoded bodies are known.
    // A single output buffer avoids retaining a copy at every nesting level.
    fn insert(&mut self, at: usize, bytes: &[u8]) -> Result<(), QueryError> {
        self.reserve(bytes.len())?;
        let end = self.out.len();
        self.out.resize(end + bytes.len(), 0);
        self.out.copy_within(at..end, at + bytes.len());
        self.out[at..at + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }
    fn coordinate(
        &mut self,
        s: &mut State,
        c: Coord,
        skip_duplicate: bool,
    ) -> Result<bool, QueryError> {
        let round = |x: f64| {
            let n = (x * self.scale).round();
            if !((i64::MIN as f64)..-(i64::MIN as f64)).contains(&n) {
                return Err(overflow());
            }
            Ok(n as i64)
        };
        let xy = [round(c.x)?, round(c.y)?];
        if skip_duplicate && xy == s.last {
            return Ok(false);
        }
        for (n, old) in xy.into_iter().zip(s.last) {
            self.put(zigzag(n.checked_sub(old).ok_or_else(overflow)?))?;
        }
        s.include(xy);
        s.last = xy;
        Ok(true)
    }
    fn line(&mut self, s: &mut State, points: &[Coord], minimum: usize) -> Result<(), QueryError> {
        let start = self.out.len();
        let mut count = points.len();
        for (i, c) in points.iter().enumerate() {
            if i % 1024 == 0 {
                check_cancelled()?;
            }
            if !self.coordinate(s, *c, i > 0 && count > minimum)? {
                count -= 1;
            }
        }
        let mut buf = [0; 10];
        let len = var(count as u64, &mut buf);
        self.insert(start, &buf[..len])
    }
    fn polygon(&mut self, s: &mut State, rings: &[Vec<Coord>]) -> Result<(), QueryError> {
        self.put(rings.len() as u64)?;
        for ring in rings {
            self.line(s, ring, 4)?;
        }
        Ok(())
    }
    fn geometry(&mut self, g: &Geom, ids: &[i64]) -> Result<Option<[[i64; 2]; 2]>, QueryError> {
        check_cancelled()?;
        let mut kind = g.type_code() as u8;
        // PostGIS uses a homogeneous Multi* body for like primitive
        // members of an ID array, including a single member.
        if let (false, GeometryCollection(children)) = (ids.is_empty(), g) {
            let first = children[0].type_code();
            if first <= 3 && children.iter().all(|p| p.type_code() == first) {
                kind = first as u8 + 3;
            }
        }
        let empty = g.is_empty();
        let flags = if empty {
            (self.flags & SIZE) | EMPTY
        } else if ids.is_empty() {
            self.flags
        } else {
            self.flags | IDS
        };
        self.reserve(2)?;
        self.out.extend_from_slice(&[kind | self.precision, flags]);
        if empty {
            if flags & SIZE != 0 {
                self.put(0)?;
            }
            return Ok(None);
        }
        let body = self.out.len();
        let mut s = State::default();
        if kind >= 4 {
            self.put(g.num_geometries() as u64)?;
            for (i, id) in ids.iter().enumerate() {
                if i % 1024 == 0 {
                    check_cancelled()?;
                }
                self.put(zigzag(*id))?;
            }
        }
        match g {
            Point(c) => {
                self.coordinate(&mut s, *c, false)?;
            }
            LineString(line) => self.line(&mut s, line, 2)?,
            Polygon(rings) => self.polygon(&mut s, rings)?,
            MultiPoint(points) => {
                for (i, c) in points.iter().enumerate() {
                    if i % 1024 == 0 {
                        check_cancelled()?;
                    }
                    self.coordinate(&mut s, *c, false)?;
                }
            }
            MultiLineString(lines) => {
                for line in lines {
                    self.line(&mut s, line, 2)?;
                }
            }
            MultiPolygon(polys) => {
                for (i, poly) in polys.iter().enumerate() {
                    if i % 1024 == 0 {
                        check_cancelled()?;
                    }
                    self.polygon(&mut s, poly)?;
                }
            }
            GeometryCollection(children) => {
                for (i, child) in children.iter().enumerate() {
                    if i % 1024 == 0 {
                        check_cancelled()?;
                    }
                    match (kind, child) {
                        (4, Point(c)) => {
                            self.coordinate(&mut s, *c, false)?;
                        }
                        (5, LineString(line)) => self.line(&mut s, line, 2)?,
                        (6, Polygon(rings)) => self.polygon(&mut s, rings)?,
                        _ => {
                            if let Some([low, high]) = self.geometry(child, &[])? {
                                s.include(low);
                                s.include(high);
                            }
                        }
                    }
                }
            }
        }
        if flags & (BBOX | SIZE) != 0 {
            let mut header = [0; 50];
            let mut end = 10;
            if let (true, Some([low, high])) = (flags & BBOX != 0, s.bounds) {
                for i in 0..2 {
                    end += var(zigzag(low[i]), &mut header[end..]);
                    let width = high[i].checked_sub(low[i]).ok_or_else(overflow)?;
                    end += var(zigzag(width), &mut header[end..]);
                }
            }
            let mut start = 10;
            if flags & SIZE != 0 {
                let size = self.out.len() - body + (end - 10);
                let len = var(size as u64, &mut header);
                start -= len;
                header.copy_within(..len, start);
            }
            self.insert(body, &header[start..end])?;
        }
        Ok(s.bounds)
    }
}
