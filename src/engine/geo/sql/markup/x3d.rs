//! XY subset of ST_AsX3D. Lines and faces use a zero elevation.
use super::*;

pub(super) fn export(g: &Geometry, digits: i32, options: i32) -> ResultOf<Value> {
    let geo = options & 2 != 0;
    if geo && g.srid != 4326 {
        return Err(bad("ST_AsX3D GeoCoordinate requires SRID 4326"));
    }
    let mut writer = Writer {
        out: Output::new(digits),
        swap: options & 1 != 0,
        geo,
    };
    if !g.geom.is_empty() {
        writer.geometry(&g.geom, false)?;
    }
    writer.out.finish()
}
struct Writer {
    out: Output,
    swap: bool,
    geo: bool,
}
impl Writer {
    fn geometry(&mut self, geom: &Geom, child: bool) -> ResultOf<()> {
        check_cancelled()?;
        if let GeometryCollection(parts) = geom {
            for part in parts {
                self.geometry(part, true)?;
            }
            return Ok(());
        }
        if child {
            self.out.push("<Shape>")?;
        }
        match geom {
            Point(p) if !child => self.xy(*p)?,
            Point(p) => self.points(std::slice::from_ref(p))?,
            MultiPoint(points) => self.points(points)?,
            LineString(line) => {
                self.out
                    .push(&format!("<LineSet  vertexCount='{}'>", line.len()))?;
                self.coordinate()?;
                self.path(line, false)?;
                self.out.push("' /></LineSet>")?;
            }
            MultiLineString(lines) => self.indexed(lines.iter(), false)?,
            Polygon(rings) => self.indexed(rings.iter(), true)?,
            MultiPolygon(parts) => self.indexed(parts.iter().flatten(), true)?,
            GeometryCollection(_) => unreachable!(),
        }
        if child {
            self.out.push("</Shape>")?;
        }
        Ok(())
    }
    fn xy(&mut self, p: Coord) -> ResultOf<()> {
        let (x, y) = if self.swap { (p.y, p.x) } else { (p.x, p.y) };
        self.out.number(x)?;
        self.out.push(" ")?;
        self.out.number(y)
    }
    fn points(&mut self, points: &[Coord]) -> ResultOf<()> {
        self.out.push("<Polypoint2D  point='")?;
        for (i, p) in points.iter().enumerate() {
            if i % 2048 == 0 {
                check_cancelled()?;
            }
            self.xy(*p)?;
            self.out.push(" ")?;
        }
        self.out.push("' />")
    }
    fn coordinate(&mut self) -> ResultOf<()> {
        self.out.push(match (self.geo, self.swap) {
            (false, _) => "<Coordinate point='",
            (true, false) => r#"<GeoCoordinate geoSystem='"GD" "WE" "longitude_first"' point='"#,
            (true, true) => r#"<GeoCoordinate geoSystem='"GD" "WE" "latitude_first"' point='"#,
        })
    }
    fn path(&mut self, path: &[Coord], trailing_space: bool) -> ResultOf<()> {
        for (i, p) in path.iter().enumerate() {
            if i % 2048 == 0 {
                check_cancelled()?;
            }
            self.xy(*p)?;
            self.out.push(if trailing_space || i + 1 != path.len() {
                " 0 "
            } else {
                " 0"
            })?;
        }
        Ok(())
    }
    // Walk twice to avoid buffering the coordinate text alongside the indices.
    fn indexed<'a>(
        &mut self,
        paths: impl Iterator<Item = &'a Vec<Coord>> + Clone,
        face: bool,
    ) -> ResultOf<()> {
        self.out.push(if face {
            "<IndexedFaceSet  convex='false' coordIndex='"
        } else {
            "<IndexedLineSet  coordIndex='"
        })?;
        let paths = paths.filter(|v| !v.is_empty()).map(|path| {
            let closed = path.len() > 1 && path.first() == path.last();
            (&path[..path.len() - usize::from(closed)], closed)
        });
        let mut base = 0;
        for (path, closed) in paths.clone() {
            if base != 0 {
                self.out.push(" -1 ")?;
            }
            for i in 0..path.len() {
                if i % 2048 == 0 {
                    check_cancelled()?;
                }
                if i != 0 {
                    self.out.push(" ")?;
                }
                self.out.push(&(base + i).to_string())?;
            }
            if closed && !face {
                self.out.push(" ")?;
                self.out.push(&base.to_string())?;
            }
            base += path.len();
        }
        self.out.push("'>")?;
        self.coordinate()?;
        for (path, _) in paths {
            self.path(path, true)?;
        }
        self.out.push(if face {
            "' /></IndexedFaceSet>"
        } else {
            "' /></IndexedLineSet>"
        })
    }
}
