use super::*;

pub(super) fn decode(
    input: &[u8],
    limit: usize,
    budget: &mut ScopedCharge,
) -> Result<Geom, QueryError> {
    let mut r = Reader {
        data: input,
        pos: 0,
        end: input.len(),
        remaining: limit.saturating_sub(4),
        budget,
    };
    let result = r.geometry(0)?;
    if r.pos != input.len() {
        return Err(r.error("trailing bytes"));
    }
    Ok(result)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    end: usize,
    remaining: usize,
    budget: &'a mut ScopedCharge,
}

struct Deltas {
    xy: [i64; 2],
    scale: f64,
}

impl Reader<'_> {
    fn error(&self, reason: &str) -> QueryError {
        geo_err(
            ER_GIS_INVALID_DATA,
            format!("Invalid TWKB at byte {} ({reason})", self.pos),
        )
    }
    fn byte(&mut self) -> Result<u8, QueryError> {
        if self.pos >= self.end {
            return Err(self.error("truncated field"));
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }
    fn var(&mut self) -> Result<u64, QueryError> {
        let mut n = 0;
        for shift in (0..=63).step_by(7) {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                return Err(self.error("varint overflow"));
            }
            n |= u64::from(b & 127) << shift;
            if b & 128 == 0 {
                return Ok(n);
            }
        }
        Err(self.error("varint overflow"))
    }
    fn signed(&mut self) -> Result<i64, QueryError> {
        self.var().map(unzigzag)
    }
    fn count(&mut self, min_bytes: usize) -> Result<usize, QueryError> {
        let n = self.var()?;
        if n > u64::from(u32::MAX) || n > ((self.end - self.pos) / min_bytes) as u64 {
            return Err(self.error("element count exceeds available bytes"));
        }
        Ok(n as usize)
    }
    // Charge the DOM before each allocation and account for the exact
    // size of the expanded SRID + WKB before serializing it.
    fn reserve(&mut self, dom: usize, wkb: usize) -> Result<(), QueryError> {
        self.remaining = self.remaining.checked_sub(wkb).ok_or_else(too_large)?;
        self.budget
            .add_non_spillable(dom.saturating_add(wkb.saturating_mul(2)))
    }
    fn point(&mut self, d: &mut Deltas) -> Result<Coord, QueryError> {
        for v in &mut d.xy {
            *v = v
                .checked_add(self.signed()?)
                .ok_or_else(|| self.error("coordinate delta overflow"))?;
        }
        Ok(Coord {
            x: d.xy[0] as f64 / d.scale,
            y: d.xy[1] as f64 / d.scale,
        })
    }
    fn points(&mut self, d: &mut Deltas, n: usize, ring: bool) -> Result<Vec<Coord>, QueryError> {
        self.reserve(
            (n + usize::from(ring)).saturating_mul(16),
            n.saturating_mul(16),
        )?;
        let mut v = Vec::with_capacity(n + usize::from(ring));
        for i in 0..n {
            if i % 1024 == 0 {
                check_cancelled()?;
            }
            v.push(self.point(d)?);
        }
        // Implicit closure is not a transmitted delta. The next ring
        // continues from the last coordinate actually read.
        if ring && v.first() != v.last() {
            self.reserve(0, 16)?;
            v.push(v[0]);
        }
        if ring && v.len() < 4 || !ring && n == 1 {
            return Err(self.error("too few line or ring points"));
        }
        Ok(v)
    }
    fn line(&mut self, d: &mut Deltas, ring: bool) -> Result<Vec<Coord>, QueryError> {
        let n = self.count(2)?;
        self.reserve(0, 4)?;
        self.points(d, n, ring)
    }
    fn polygon(&mut self, d: &mut Deltas) -> Result<Vec<Vec<Coord>>, QueryError> {
        let n = self.count(1)?;
        self.reserve(n.saturating_mul(24), 4)?;
        let mut rings = Vec::with_capacity(n);
        for _ in 0..n {
            rings.push(self.line(d, true)?);
        }
        Ok(rings)
    }
    fn geometry(&mut self, depth: u32) -> Result<Geom, QueryError> {
        if depth > 32 {
            return Err(self.error("excessive geometry depth"));
        }
        check_cancelled()?;
        let header = self.byte()?;
        let kind = header & 15;
        let flags = self.byte()?;
        if !(1..=7).contains(&kind) || flags & 0xe0 != 0 {
            return Err(self.error("unknown type or metadata bits"));
        }
        if flags & IDS != 0 && kind < 4 {
            return Err(self.error("ID list requires a collection"));
        }
        if flags & EXTENDED != 0 {
            let dims = self.byte()?;
            if dims != 0 {
                return Err(geo_err(
                    crate::error::catalog::ER_DIMENSION_UNSUPPORTED,
                    format!("ST_GeomFromTWKB supports XY only at byte {}", self.pos - 1),
                ));
            }
        }
        let parent = self.end;
        if flags & SIZE != 0 {
            let n = self.count(1)?;
            self.end = self.pos + n;
        }
        if flags & BBOX != 0 {
            for _ in 0..2 {
                let low = self.signed()?;
                let width = self.signed()?;
                if width < 0 || low.checked_add(width).is_none() {
                    return Err(self.error("invalid bounding box"));
                }
            }
        }
        let mut d = Deltas {
            xy: [0, 0],
            scale: 10f64.powi(unzigzag(u64::from(header >> 4)) as i32),
        };
        self.reserve(0, 5)?;
        let result = if flags & EMPTY != 0 {
            if flags & (BBOX | IDS) != 0 {
                return Err(self.error("empty geometry with bounds or IDs"));
            }
            self.reserve(0, 4)?;
            match kind {
                1 => return Err(self.error("empty POINT cannot be represented")),
                2 => LineString(vec![]),
                3 => Polygon(vec![]),
                4 => MultiPoint(vec![]),
                5 => MultiLineString(vec![]),
                6 => MultiPolygon(vec![]),
                _ => GeometryCollection(vec![]),
            }
        } else {
            match kind {
                1 => {
                    self.reserve(0, 16)?;
                    Point(self.point(&mut d)?)
                }
                2 => LineString(self.line(&mut d, false)?),
                3 => Polygon(self.polygon(&mut d)?),
                _ => {
                    let n = self.count(if kind == 4 || kind == 7 { 2 } else { 1 })?;
                    if flags & IDS != 0 {
                        for i in 0..n {
                            if i % 1024 == 0 {
                                check_cancelled()?;
                            }
                            self.signed()?;
                        }
                    }
                    self.reserve(0, 4)?;
                    if depth == 32 && kind < 7 && n != 0 {
                        return Err(self.error("excessive geometry depth"));
                    }
                    match kind {
                        4 => {
                            self.reserve(n.saturating_mul(16), n.saturating_mul(21))?;
                            let mut v = Vec::with_capacity(n);
                            for i in 0..n {
                                if i % 1024 == 0 {
                                    check_cancelled()?;
                                }
                                v.push(self.point(&mut d)?);
                            }
                            // MultiPoint uses a separate WKB header for every point.
                            MultiPoint(v)
                        }
                        5 => {
                            self.reserve(n.saturating_mul(24), n.saturating_mul(5))?;
                            let mut v = Vec::with_capacity(n);
                            for _ in 0..n {
                                let line = self.line(&mut d, false)?;
                                if line.is_empty() {
                                    return Err(self.error("empty MultiLineString member"));
                                }
                                v.push(line);
                            }
                            MultiLineString(v)
                        }
                        6 => {
                            self.reserve(n.saturating_mul(24), n.saturating_mul(5))?;
                            let mut v = Vec::with_capacity(n);
                            for i in 0..n {
                                if i % 1024 == 0 {
                                    check_cancelled()?;
                                }
                                v.push(self.polygon(&mut d)?);
                            }
                            MultiPolygon(v)
                        }
                        _ => {
                            self.reserve(n.saturating_mul(std::mem::size_of::<Geom>()), 0)?;
                            let mut v = Vec::with_capacity(n);
                            for _ in 0..n {
                                v.push(self.geometry(depth + 1)?);
                            }
                            GeometryCollection(v)
                        }
                    }
                }
            }
        };
        if flags & SIZE != 0 && self.pos != self.end {
            return Err(self.error("size field does not match payload"));
        }
        self.end = parent;
        Ok(result)
    }
}
