//! Geometry fragments and single MARC records. No DTD, external resource, XLink or document
//! processing. Bound the XML structure separately from WKB nesting.
use super::*;
use quick_xml::{events::Event, Reader, XmlVersion};

#[derive(Default)]
pub(super) struct Node {
    pub(super) name: String,
    attrs: Vec<(String, String)>,
    pub(super) text: String,
    pub(super) children: Vec<Node>,
}
impl Node {
    pub(super) fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    fn single(&self) -> ResultOf<&Node> {
        match &self.children[..] {
            [n] if self.text.trim().is_empty() => Ok(n),
            _ => Err(invalid()),
        }
    }
    fn content(&self) -> ResultOf<&str> {
        if !self.children.is_empty() {
            return Err(invalid());
        }
        Ok(self.text.trim())
    }
    fn empty(&self) -> bool {
        self.children.is_empty() && self.text.trim().is_empty()
    }
}
fn invalid() -> QueryError {
    invalid_gis_data("spatial XML")
}
fn local(s: &str) -> ResultOf<&str> {
    let (prefix, name) = s.split_once(':').map_or((None, s), |(p, n)| (Some(p), n));
    if !xml::valid_name(name) || prefix.is_some_and(|p| !xml::valid_name(p)) {
        return Err(invalid());
    }
    Ok(name)
}
fn document(s: &str, marc: bool, charge: &mut ScopedCharge) -> ResultOf<Node> {
    let mut reader = Reader::from_str(s);
    let cfg = reader.config_mut();
    cfg.expand_empty_elements = true;
    cfg.check_comments = true;
    let mut stack = vec![Node::default()];
    let mut declared = false;
    loop {
        check_cancelled()?;
        match reader.read_event().map_err(|_| invalid())? {
            Event::Start(tag) => {
                if stack.len() > 144 || stack.len() == 1 && !stack[0].children.is_empty() {
                    return Err(invalid());
                }
                charge.add_non_spillable(4 * size_of::<Node>())?;
                let mut n = Node {
                    name: local(tag.name().as_ref())?.to_owned(),
                    ..Node::default()
                };
                for (i, a) in tag.attributes().enumerate() {
                    if i >= 64 {
                        return Err(invalid());
                    }
                    let attr = a.map_err(|_| invalid())?;
                    let k = local(attr.key.as_ref())?;
                    let v = attr
                        .normalized_value(XmlVersion::Implicit1_0)
                        .map_err(|_| invalid())?;
                    if attr.key.as_ref().starts_with("xmlns:") {
                        continue;
                    }
                    if k == "href" {
                        return Err(bad("Spatial XML references are unsupported"));
                    }
                    if !marc && matches!(k, "dimension" | "srsDimension") && v != "2" {
                        return Err(bad("Spatial XML requires XY coordinates"));
                    }
                    if (marc && matches!(k, "code" | "tag"))
                        || (!marc
                            && matches!(
                                k,
                                "srsName" | "decimal" | "cs" | "ts" | "interpolation" | "count"
                            ))
                    {
                        if n.attr(k).is_some() {
                            return Err(invalid());
                        }
                        charge.add_non_spillable(4 * size_of::<(String, String)>())?;
                        n.attrs.push((k.to_owned(), v.into_owned()));
                    }
                }
                stack.push(n);
            }
            Event::End(_) => {
                if stack.len() < 2 {
                    return Err(invalid());
                }
                let n = stack.pop().unwrap();
                if !n.children.is_empty() && !n.text.trim().is_empty() {
                    return Err(invalid());
                }
                stack.last_mut().unwrap().children.push(n);
            }
            Event::Text(t) => stack.last_mut().unwrap().text.push_str(&t),
            Event::CData(t) if stack.len() > 1 => stack.last_mut().unwrap().text.push_str(&t),
            Event::GeneralRef(r) if stack.len() > 1 => {
                let c = r
                    .resolve_char_ref()
                    .map_err(|_| invalid())?
                    .or_else(|| {
                        if marc {
                            quick_xml::escape::resolve_predefined_entity(&r)?
                                .chars()
                                .next()
                        } else {
                            None
                        }
                    })
                    .ok_or_else(invalid)?;
                stack.last_mut().unwrap().text.push(c);
            }
            Event::Comment(_) => {}
            Event::Decl(d) if !declared && stack.len() == 1 && stack[0].empty() => {
                d.version().map_err(|_| invalid())?;
                if let Some(enc) = d.encoding() {
                    if !enc.map_err(|_| invalid())?.eq_ignore_ascii_case("UTF-8") {
                        return Err(invalid());
                    }
                }
                declared = true;
            }
            Event::Eof => break,
            _ => return Err(invalid()),
        }
    }
    if stack.len() != 1 || !stack[0].text.trim().is_empty() || stack[0].children.len() != 1 {
        return Err(invalid());
    }
    Ok(stack[0].children.pop().unwrap())
}

#[derive(Clone, Copy, Default)]
struct Crs {
    srid: u32,
    swap: bool,
}
impl Crs {
    fn read(s: &str) -> ResultOf<Self> {
        let (value, urn) = if let Some(id) = s
            .strip_prefix("EPSG:")
            .or_else(|| s.strip_prefix("http://www.opengis.net/gml/srs/epsg.xml#"))
        {
            (id, false)
        } else if let Some(rest) = s
            .strip_prefix("urn:ogc:def:crs:EPSG:")
            .or_else(|| s.strip_prefix("urn:x-ogc:def:crs:EPSG:"))
        {
            (rest.rsplit(':').next().ok_or_else(invalid)?, true)
        } else {
            return Err(invalid());
        };
        let srid = value.parse::<u32>().map_err(|_| invalid())?;
        if srid == 0 {
            return Err(invalid());
        }
        super::super::super::srs::require(srid, "ST_GeomFromGML")?;
        Ok(Self {
            srid,
            swap: urn && super::super::super::internal_axis_swap(srid)?,
        })
    }
}

struct Decoder<'a> {
    kml: bool,
    target: u32,
    vertices: usize,
    charge: &'a mut ScopedCharge,
}

pub(super) fn import(op: &str, args: &[Value]) -> ResultOf<Value> {
    let kml = op == "ST_GEOMFROMKML";
    let mut charge = geometry_workspace(&args[..1], 5)?;
    let marc = op == "ST_GEOMFROMMARC21";
    let root = document(string(&args[0], op)?, marc, &mut charge)?;
    if marc {
        return match marc::import(&root, &mut charge)? {
            Some(g) => finish(Geometry::new(0, g)),
            None => Ok(Value::Null),
        };
    }
    let mut reader = Decoder {
        kml,
        target: if kml { 4326 } else { 0 },
        vertices: 0,
        charge: &mut charge,
    };
    let geom = reader.geometry(&root, Crs::default(), 0)?;
    let mut srid = reader.target;
    if let Some(v) = args.get(1) {
        let n = integer_option(v, op)?;
        if n < 0 {
            return Err(invalid());
        }
        if n != 0 {
            srid = n as u32;
        }
    }
    let mut g = Geometry::new(srid, geom);
    planar::external_axes(&mut g)?;
    finish(g)
}

fn finish(g: Geometry) -> ResultOf<Value> {
    check_cancelled()?;
    let value = geom_to_value(g)?;
    if matches!(&value,Value::Geometry(b) if b.len() as u64>crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes())
    {
        return Err(limit());
    }
    Ok(value)
}

fn scalar(s: &str, decimal: &str) -> ResultOf<f64> {
    let n = if decimal == "." {
        s.trim().parse::<f64>()
    } else {
        s.trim().replace(decimal, ".").parse::<f64>()
    };
    n.ok().filter(|n| n.is_finite()).ok_or_else(invalid)
}
impl Decoder<'_> {
    fn coordinate(&mut self, points: &mut Vec<Coord>, x: f64, y: f64, crs: Crs) -> ResultOf<()> {
        if self.vertices % 2048 == 0 {
            check_cancelled()?;
        }
        self.vertices += 1;
        constructive::check_vertices("spatial XML", self.vertices)?;
        self.charge.add_non_spillable(4 * size_of::<Coord>())?;
        points.push(if crs.swap {
            Coord { x: y, y: x }
        } else {
            Coord { x, y }
        });
        Ok(())
    }
    fn crs(&mut self, n: &Node, parent: Crs) -> ResultOf<Crs> {
        if self.kml {
            return Ok(parent);
        }
        if let Some(s) = n.attr("srsName") {
            let crs = Crs::read(s)?;
            if self.target == 0 {
                self.target = crs.srid;
            }
            Ok(crs)
        } else {
            Ok(parent)
        }
    }
    fn sequence(&mut self, n: &Node, base: Crs) -> ResultOf<Vec<Coord>> {
        let mut points = Vec::new();
        for child in &n.children {
            let crs = self.crs(child, base)?;
            let start = points.len();
            match child.name.as_str() {
                "coordinates" => {
                    let dec = child.attr("decimal").unwrap_or(".");
                    let cs = child.attr("cs").unwrap_or(",");
                    let ts = child.attr("ts").unwrap_or(" ");
                    if [dec, cs, ts].iter().any(|s| s.chars().count() != 1)
                        || cs == ts
                        || dec == cs
                        || dec == ts
                    {
                        return Err(invalid());
                    }
                    let text = child.content()?;
                    // Read one pair at a time so whitespace around the
                    // coordinate separator is accepted in KML fragments.
                    let mut tail = text.trim();
                    while !tail.is_empty() {
                        let (x, rest) = tail.split_once(cs).ok_or_else(invalid)?;
                        let rest = rest.trim_start();
                        let end = if ts == " " {
                            rest.find(char::is_whitespace)
                        } else {
                            rest.find(ts)
                        }
                        .unwrap_or(rest.len());
                        let y = &rest[..end];
                        self.coordinate(&mut points, scalar(x, dec)?, scalar(y, dec)?, crs)?;
                        tail = rest[end..]
                            .strip_prefix(ts)
                            .unwrap_or(&rest[end..])
                            .trim_start();
                    }
                }
                "pos" | "posList" if !self.kml => {
                    let mut iter = child.content()?.split_whitespace();
                    while let Some(x) = iter.next() {
                        let y = iter.next().ok_or_else(invalid)?;
                        self.coordinate(&mut points, scalar(x, ".")?, scalar(y, ".")?, crs)?;
                    }
                    if child.name == "pos" && points.len() != start + 1 {
                        return Err(invalid());
                    }
                    if let Some(count) = child.attr("count") {
                        if count.parse::<usize>().ok() != Some(points.len() - start) {
                            return Err(invalid());
                        }
                    }
                }
                "coord" if !self.kml => {
                    let [x, y] = &child.children[..] else {
                        return Err(invalid());
                    };
                    if x.name != "X" || y.name != "Y" {
                        return Err(invalid());
                    }
                    self.coordinate(
                        &mut points,
                        scalar(x.content()?, ".")?,
                        scalar(y.content()?, ".")?,
                        crs,
                    )?;
                }
                "extrude" | "altitudeMode" | "tessellate" if self.kml => continue,
                _ => return Err(invalid()),
            }
            if points.len() == start {
                return Err(invalid());
            }
            if crs.srid != 0 && crs.srid != self.target {
                let coords = points.split_off(start);
                let part = if coords.len() == 1 {
                    Point(coords[0])
                } else {
                    LineString(coords)
                };
                let mut g = Geometry::new(crs.srid, part);
                planar::external_axes(&mut g)?;
                validate_geometry_srs(&g, "ST_GeomFromGML")?;
                let mut g = project(g, self.target, "ST_GeomFromGML")?;
                planar::external_axes(&mut g)?;
                match g.geom {
                    Point(p) => points.push(p),
                    LineString(v) => points.extend(v),
                    _ => unreachable!(),
                }
            }
        }
        if !n.text.trim().is_empty() {
            return Err(invalid());
        }
        Ok(points)
    }

    fn ring(&mut self, n: &Node, parent: Crs) -> ResultOf<Vec<Coord>> {
        if n.name != "LinearRing" {
            return Err(invalid());
        }
        let crs = self.crs(n, parent)?;
        let mut v = self.sequence(n, crs)?;
        if self.kml && v.len() >= 3 && v.first() != v.last() {
            v.push(v[0]);
        }
        if v.len() < 4 || v.first() != v.last() {
            return Err(invalid());
        }
        Ok(v)
    }
    fn polygon(&mut self, n: &Node, parent: Crs) -> ResultOf<Geom> {
        let mut rings = Vec::new();
        for child in &n.children {
            let outer = match child.name.as_str() {
                "outerBoundaryIs" => true,
                "innerBoundaryIs" => false,
                "exterior" if !self.kml => true,
                "interior" if !self.kml => false,
                "extrude" | "altitudeMode" | "tessellate" if self.kml => continue,
                _ => return Err(invalid()),
            };
            if outer != rings.is_empty() {
                return Err(invalid());
            }
            let crs = self.crs(child, parent)?;
            rings.push(self.ring(child.single()?, crs)?);
        }
        if rings.is_empty() && (self.kml || !n.empty()) {
            return Err(invalid());
        }
        Ok(Polygon(rings))
    }
    fn curve(&mut self, n: &Node, crs: Crs) -> ResultOf<Geom> {
        let segments = n.single()?;
        if segments.name != "segments" || segments.children.is_empty() {
            return Err(invalid());
        }
        let mut out = Vec::new();
        for seg in &segments.children {
            if seg.name != "LineStringSegment"
                || seg.attr("interpolation").is_some_and(|s| s != "linear")
            {
                return Err(invalid());
            }
            let local = self.crs(seg, crs)?;
            let mut line = self.sequence(seg, local)?;
            if line.len() < 2 {
                return Err(invalid());
            }
            if !out.is_empty() {
                if line.first() != out.last() {
                    return Err(invalid());
                }
                out.pop();
            }
            out.append(&mut line);
        }
        Ok(LineString(out))
    }

    fn geometry(&mut self, n: &Node, parent: Crs, depth: u32) -> ResultOf<Geom> {
        check_cancelled()?;
        if depth > 32 || !n.text.trim().is_empty() {
            return Err(invalid());
        }
        let crs = self.crs(n, parent)?;
        match n.name.as_str() {
            "Point" => {
                let v = self.sequence(n, crs)?;
                if v.len() != 1 {
                    return Err(invalid());
                }
                Ok(Point(v[0]))
            }
            "LineString" => {
                let v = self.sequence(n, crs)?;
                if v.len() < 2 && (self.kml || !n.empty()) {
                    return Err(invalid());
                }
                Ok(LineString(v))
            }
            "LinearRing" if !self.kml => Ok(Polygon(vec![self.ring(n, parent)?])),
            "Polygon" => self.polygon(n, crs),
            "Curve" if !self.kml => self.curve(n, crs),
            "Surface" if !self.kml => {
                let patches = n.single()?;
                let patch = patches.single()?;
                if patches.name != "patches" || patch.name != "PolygonPatch" {
                    return Err(invalid());
                }
                self.polygon(patch, crs)
            }
            "MultiGeometry" if self.kml => {
                let mut parts = Vec::new();
                for child in &n.children {
                    parts.push(self.geometry(child, crs, depth + 1)?);
                }
                planar::collection("ST_COLLECTIONHOMOGENIZE", GeometryCollection(parts), None)
            }
            _ if !self.kml => self.collection(n, crs, depth),
            _ => Err(invalid()),
        }
    }

    fn collection(&mut self, n: &Node, crs: Crs, depth: u32) -> ResultOf<Geom> {
        let (tag, mut result) = match n.name.as_str() {
            "MultiPoint" => ("pointMember", MultiPoint(Vec::new())),
            "MultiLineString" => ("lineStringMember", MultiLineString(Vec::new())),
            "MultiCurve" => ("curveMember", MultiLineString(Vec::new())),
            "MultiPolygon" => ("polygonMember", MultiPolygon(Vec::new())),
            "MultiSurface" => ("surfaceMember", MultiPolygon(Vec::new())),
            "MultiGeometry" => ("geometryMember", GeometryCollection(Vec::new())),
            _ => return Err(invalid()),
        };
        for group in &n.children {
            let member_crs = self.crs(group, crs)?;
            let children = if group.name == tag {
                std::slice::from_ref(group.single()?)
            } else if group.name.strip_suffix('s') == Some(tag) {
                group.children.as_slice()
            } else {
                return Err(invalid());
            };
            for child in children {
                match (&mut result, self.geometry(child, member_crs, depth + 1)?) {
                    (MultiPoint(v), Point(p)) => v.push(p),
                    (MultiLineString(v), LineString(p)) => v.push(p),
                    (MultiPolygon(v), Polygon(p)) => v.push(p),
                    (GeometryCollection(v), part) => v.push(part),
                    _ => return Err(invalid()),
                }
            }
        }
        Ok(result)
    }
}
