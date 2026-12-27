use super::*;

pub(super) fn export(op: &str, g: &Geometry, version: i32, opts: &[Value]) -> ResultOf<Value> {
    let kml = op == "ST_ASKML";
    let digits = option(opts.first(), op, 15)?;
    let flags = if kml { 0 } else { option(opts.get(1), op, 0)? };
    if flags & 8 != 0 {
        return Err(bad("ST_AsGML does not support option 8"));
    }
    let prefix = match opts.get(if kml { 1 } else { 2 }) {
        None | Some(Value::Null) => {
            if kml {
                ""
            } else {
                "gml"
            }
        }
        Some(v) => string(v, op)?,
    };
    if !prefix.is_empty() && !valid_name(prefix) {
        return Err(bad(format!("Invalid XML prefix for {op}")));
    }
    let id = match opts.get(3) {
        Some(v) if !matches!(v, Value::Null) && version == 3 => Some(string(v, op)?),
        _ => None,
    };
    let v3 = !kml && version == 3;
    let mut writer = Xml {
        out: Output::new(digits),
        kml,
        v3,
        prefix,
        id,
        dims: v3 && flags & 2 == 0,
        curve: v3 && flags & 4 == 0,
        swap: v3 && flags & 16 != 0,
        srs: if kml || g.srid == 0 {
            String::new()
        } else {
            let style = if flags & 1 == 0 {
                "EPSG:"
            } else {
                "urn:ogc:def:crs:EPSG::"
            };
            format!(" srsName=\"{style}{}\"", g.srid)
        },
    };
    if flags & 32 != 0 {
        writer.envelope(&g.geom)?;
    } else if g.geom.is_empty() {
        return Ok(Value::Null);
    } else {
        writer.geometry(&g.geom, true)?;
    }
    writer.out.finish()
}

pub(super) fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| {
            c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | '\u{b7}' | '\u{300}'..='\u{36f}')
        })
}

struct Xml<'a> {
    out: Output,
    kml: bool,
    v3: bool,
    dims: bool,
    curve: bool,
    swap: bool,
    srs: String,
    prefix: &'a str,
    id: Option<&'a str>,
}
impl Xml<'_> {
    fn name(&mut self, tag: &str) -> ResultOf<()> {
        if !self.prefix.is_empty() {
            self.out.push(self.prefix)?;
            self.out.push(":")?;
        }
        self.out.push(tag)
    }
    fn start(&mut self, tag: &str) -> ResultOf<()> {
        self.out.push("<")?;
        self.name(tag)
    }
    fn end(&mut self, tag: &str) -> ResultOf<()> {
        self.out.push("</")?;
        self.name(tag)?;
        self.out.push(">")
    }
    fn open(&mut self, tag: &str) -> ResultOf<()> {
        self.start(tag)?;
        self.out.push(">")
    }
    fn begin(&mut self, tag: &str, root: bool, empty: bool) -> ResultOf<()> {
        check_cancelled()?;
        self.start(tag)?;
        if root {
            self.out.push(&self.srs)?;
        }
        if let Some(id) = self.id {
            self.out.push(" ")?;
            self.name("id")?;
            self.out.push("=\"")?;
            let mut start = 0;
            for (i, c) in id.char_indices() {
                let escaped = match c {
                    '&' => "&amp;",
                    '<' => "&lt;",
                    '>' => "&gt;",
                    '"' => "&quot;",
                    '\r' => "&#13;",
                    '\t' | '\n' => continue,
                    '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {
                        return Err(bad("Invalid XML character in GML id"))
                    }
                    _ => continue,
                };
                self.out.push(&id[start..i])?;
                self.out.push(escaped)?;
                start = i + c.len_utf8();
            }
            self.out.push(&id[start..])?;
            self.out.push("\"")?;
        }
        self.out.push(if empty { "/>" } else { ">" })
    }
    fn dimension(&mut self) -> ResultOf<()> {
        if self.dims {
            self.out.push(" srsDimension=\"2\"")?;
        }
        Ok(())
    }
    fn pair(&mut self, p: Coord) -> ResultOf<()> {
        let (x, y) = if self.swap { (p.y, p.x) } else { (p.x, p.y) };
        self.out.number(x)?;
        self.out.push(if self.v3 { " " } else { "," })?;
        self.out.number(y)
    }
    fn coords(&mut self, points: &[Coord], point: bool) -> ResultOf<()> {
        let tag = if !self.v3 {
            "coordinates"
        } else if point {
            "pos"
        } else {
            "posList"
        };
        self.start(tag)?;
        self.dimension()?;
        self.out.push(">")?;
        for (i, &p) in points.iter().enumerate() {
            if i % 2048 == 0 {
                check_cancelled()?;
            }
            if i > 0 {
                self.out.push(" ")?;
            }
            self.pair(p)?;
        }
        self.end(tag)
    }
    fn point(&mut self, p: &Coord, root: bool) -> ResultOf<()> {
        self.begin("Point", root, false)?;
        self.coords(std::slice::from_ref(p), true)?;
        self.end("Point")
    }
    fn line(&mut self, points: &[Coord], root: bool) -> ResultOf<()> {
        let tag = if self.curve { "Curve" } else { "LineString" };
        self.begin(tag, root, points.is_empty())?;
        if points.is_empty() {
            return Ok(());
        }
        if self.curve {
            self.open("segments")?;
            self.open("LineStringSegment")?;
        }
        self.coords(points, false)?;
        if self.curve {
            self.end("LineStringSegment")?;
            self.end("segments")?;
        }
        self.end(tag)
    }
    fn polygon(&mut self, rings: &[Vec<Coord>], root: bool) -> ResultOf<()> {
        self.begin("Polygon", root, rings.is_empty())?;
        if rings.is_empty() {
            return Ok(());
        }
        for (i, r) in rings.iter().enumerate() {
            let tag = match (self.v3, i) {
                (true, 0) => "exterior",
                (true, _) => "interior",
                (false, 0) => "outerBoundaryIs",
                (false, _) => "innerBoundaryIs",
            };
            self.open(tag)?;
            self.open("LinearRing")?;
            self.coords(r, false)?;
            self.end("LinearRing")?;
            self.end(tag)?;
        }
        self.end("Polygon")
    }
    fn multi<T>(
        &mut self,
        items: &[T],
        root: bool,
        tags: (&str, &str),
        mut emit: impl FnMut(&mut Self, &T) -> ResultOf<()>,
    ) -> ResultOf<()> {
        let (tag, member) = if self.kml {
            ("MultiGeometry", "")
        } else {
            tags
        };
        self.begin(tag, root, items.is_empty())?;
        if items.is_empty() {
            return Ok(());
        }
        for item in items {
            if !self.kml {
                self.open(member)?;
            }
            emit(self, item)?;
            if !self.kml {
                self.end(member)?;
            }
        }
        self.end(tag)
    }
    fn geometry(&mut self, g: &Geom, root: bool) -> ResultOf<()> {
        match g {
            Point(p) => self.point(p, root),
            LineString(v) => self.line(v, root),
            Polygon(r) => self.polygon(r, root),
            MultiPoint(v) => self.multi(v, root, ("MultiPoint", "pointMember"), |w, p| {
                w.point(p, false)
            }),
            MultiLineString(v) => self.multi(
                v,
                root,
                if self.v3 {
                    ("MultiCurve", "curveMember")
                } else {
                    ("MultiLineString", "lineStringMember")
                },
                |w, p| w.line(p, false),
            ),
            MultiPolygon(v) => self.multi(
                v,
                root,
                if self.v3 {
                    ("MultiSurface", "surfaceMember")
                } else {
                    ("MultiPolygon", "polygonMember")
                },
                |w, p| w.polygon(p, false),
            ),
            GeometryCollection(_) if self.kml => {
                Err(bad("ST_AsKML does not support GeometryCollection"))
            }
            GeometryCollection(v) => {
                self.multi(v, root, ("MultiGeometry", "geometryMember"), |w, p| {
                    w.geometry(p, false)
                })
            }
        }
    }
    fn envelope(&mut self, g: &Geom) -> ResultOf<()> {
        let tag = if self.v3 { "Envelope" } else { "Box" };
        self.start(tag)?;
        self.out.push(&self.srs)?;
        let Some(b) = measures::shell_bounds(g) else {
            return self.out.push("/>");
        };
        // PostGIS stores a float bounding box except for small primitives.
        let exact = match g {
            Point(_) => true,
            LineString(v) => v.len() <= 2,
            MultiPoint(v) => v.len() == 1,
            MultiLineString(v) => v.len() == 1 && v[0].len() <= 2,
            _ => false,
        };
        let bound = |x, upper| {
            if exact {
                x
            } else {
                measures::outward(x, upper)
            }
        };
        let lo = Coord {
            x: bound(b.minx, false),
            y: bound(b.miny, false),
        };
        let hi = Coord {
            x: bound(b.maxx, true),
            y: bound(b.maxy, true),
        };
        self.dimension()?;
        self.out.push(">")?;
        if self.v3 {
            for (name, p) in [("lowerCorner", lo), ("upperCorner", hi)] {
                self.open(name)?;
                self.pair(p)?;
                self.end(name)?;
            }
        } else {
            self.coords(&[lo, hi], false)?;
        }
        self.end(tag)
    }
}
