//! MARC 21 field 034 stores geographic extents, not the original shapes.
use super::*;
use parse::Node;

enum Unit {
    Degrees,
    Minutes,
    Seconds,
}
struct Format {
    hemisphere: bool,
    unit: Unit,
    comma: bool,
    digits: usize,
}
impl Format {
    fn parse(template: &str) -> ResultOf<Self> {
        let invalid = || {
            bad("ST_AsMARC21 expects [h]ddd.d, [h]dddmm.m or [h]dddmmss[.s] with at most 24 fractional digits")
        };
        let hemisphere = template.starts_with('h');
        let body = template.strip_prefix('h').unwrap_or(template);
        let (integer, fraction) = body.split_once(['.', ',']).unwrap_or((body, ""));
        let (unit, token) = match integer {
            "ddd" => (Unit::Degrees, b'd'),
            "dddmm" => (Unit::Minutes, b'm'),
            "dddmmss" => (Unit::Seconds, b's'),
            _ => return Err(invalid()),
        };
        if (fraction.is_empty() && body != "dddmmss")
            || fraction.len() > 24
            || !fraction.bytes().all(|b| b == token)
        {
            return Err(invalid());
        }
        Ok(Self {
            hemisphere,
            unit,
            comma: body.contains(','),
            digits: fraction.len(),
        })
    }

    fn coordinate(&self, out: &mut Output, value: f64, longitude: bool) -> ResultOf<()> {
        if self.hemisphere {
            out.push(match (longitude, value > 0.) {
                (true, true) => "E",
                (true, false) => "W",
                (false, true) => "N",
                (false, false) => "S",
            })?;
        } else if value < 0. {
            // Retain the sign even when the integer degree component is zero.
            out.push("-")?;
        }
        let v = value.abs();
        let digits = self.digits;
        let frac_width = digits + usize::from(digits > 0);
        let field = match self.unit {
            Unit::Degrees => format!("{v:0width$.digits$}", width = 3 + frac_width),
            Unit::Minutes => {
                let m = v.fract() * 60.;
                format!("{:03}{m:0width$.digits$}", v as u32, width = 2 + frac_width)
            }
            Unit::Seconds => {
                let m = v.fract() * 60.;
                let mut whole = m as u32;
                let mut seconds = m.fract() * 60.;
                // A rounded 60 seconds contributes one minute. Retain the
                // requested fractional width even at a minute boundary.
                if digits == 0 {
                    seconds = seconds.round();
                }
                if seconds >= 59.5 && format!("{seconds:.digits$}").starts_with("60") {
                    whole += 1;
                    seconds = 0.;
                }
                format!(
                    "{:03}{whole:02}{seconds:0width$.digits$}",
                    v as u32,
                    width = 2 + frac_width
                )
            }
        };
        if self.comma {
            out.push(&field.replace('.', ","))
        } else {
            out.push(&field)
        }
    }
}
pub(super) fn export(g: Geometry, fmt: Option<&Value>) -> ResultOf<Value> {
    use crate::engine::geo::srs::{require, SrsKind};
    if g.srid == 0 || require(g.srid, "ST_AsMARC21")?.kind != SrsKind::Geographic {
        return Err(bad("ST_AsMARC21 requires a known geographic SRID"));
    }
    if g.geom.is_empty() {
        return Ok(Value::Null);
    }
    let format = Format::parse(
        fmt.map(|v| string(v, "ST_AsMARC21"))
            .transpose()?
            .unwrap_or("hdddmmss"),
    )?;
    let mut out = Output::new(0);
    out.push(r#"<record xmlns="http://www.loc.gov/MARC21/slim">"#)?;
    // Split exactly one level. Nested collections contribute one envelope.
    for part in planar::parts(g.geom) {
        check_cancelled()?;
        let b = part
            .mbr()
            .ok_or_else(|| bad("ST_AsMARC21 cannot bound an empty component"))?;
        out.push(r#"<datafield tag="034" ind1="1" ind2=" "><subfield code="a">a</subfield>"#)?;
        for (code, value, longitude) in [
            ("d", b.minx, true),
            ("e", b.maxx, true),
            ("f", b.maxy, false),
            ("g", b.miny, false),
        ] {
            out.push("<subfield code=\"")?;
            out.push(code)?;
            out.push("\">")?;
            format.coordinate(&mut out, value, longitude)?;
            out.push("</subfield>")?;
        }
        out.push("</datafield>")?;
    }
    out.push("</record>")?;
    out.finish()
}

fn invalid() -> QueryError {
    invalid_gis_data("ST_GeomFromMARC21")
}
fn coordinate(s: &str) -> ResultOf<f64> {
    let (negative, s) = match s.as_bytes().first() {
        Some(b'W' | b'S' | b'-') => (true, &s[1..]),
        Some(b'E' | b'N' | b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (whole, frac) = s.split_once(['.', ',']).unwrap_or((s, ""));
    if !(3..=7).contains(&whole.len())
        || (whole.len() != s.len() && whole.len() % 2 == 0)
        || !whole
            .bytes()
            .chain(frac.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    // All components above are ASCII. Only the least significant one
    // may have a decimal part. Both separators are accepted.
    let parse = |v: &str| -> ResultOf<f64> {
        if v.contains(',') {
            v.replace(',', ".").parse()
        } else {
            v.parse()
        }
        .map_err(|_| invalid())
    };
    let n = match whole.len() {
        3 => parse(s)?,
        4 | 5 => parse(&s[..3])? + parse(&s[3..])? / 60.,
        _ => parse(&s[..3])? + parse(&s[3..5])? / 60. + parse(&s[5..])? / 3600.,
    };
    // A west or south zero retains its sign in PostGIS EWKB.
    Ok(if negative { -n } else { n })
}

fn extent([west, east, north, south]: [f64; 4]) -> Geom {
    // PostGIS treats bounds coincident at seven decimal places as a point.
    let coincident = |a: f64, b: f64| (a - 1e-7..=a + 1e-7).contains(&b);
    if coincident(west, east) && coincident(south, north) {
        return Point(Coord { x: west, y: south });
    }
    let nw = Coord { x: west, y: north };
    let ne = Coord { x: east, y: north };
    let se = Coord { x: east, y: south };
    let sw = Coord { x: west, y: south };
    // Keep the first corner fixed and orient even reversed bounds clockwise.
    Polygon(vec![if (west > east) != (south > north) {
        vec![nw, sw, se, ne, nw]
    } else {
        vec![nw, ne, se, sw, nw]
    }])
}
pub(super) fn import(root: &Node, charge: &mut ScopedCharge) -> ResultOf<Option<Geom>> {
    if root.name != "record" {
        return Err(invalid());
    }
    let mut parts = Vec::new();
    for field in &root.children {
        check_cancelled()?;
        if field.name != "datafield" || field.attr("tag") != Some("034") {
            continue;
        }
        let mut bounds = [None; 4];
        for sub in &field.children {
            if sub.name != "subfield" {
                continue;
            }
            let Some([code @ b'd'..=b'g']) = sub.attr("code").map(str::as_bytes) else {
                continue;
            };
            if !sub.children.is_empty() {
                return Err(invalid());
            }
            bounds[usize::from(*code - b'd')] = Some(coordinate(&sub.text)?);
        }
        match bounds {
            [None, None, None, None] => continue,
            [Some(w), Some(e), Some(n), Some(s)] => {
                charge.add_non_spillable(4 * size_of::<Geom>() + 10 * size_of::<Coord>())?;
                parts.push(extent([w, e, n, s]));
            }
            _ => {
                return Err(bad(
                    "Incomplete MARC21 field 034 requires subfields d, e, f and g",
                ))
            }
        }
    }
    if parts.len() < 2 {
        return Ok(parts.pop());
    }
    if parts.iter().all(|g| matches!(g, Point(_))) || parts.iter().all(|g| matches!(g, Polygon(_)))
    {
        return planar::collection("ST_COLLECTIONHOMOGENIZE", GeometryCollection(parts), None)
            .map(Some);
    }
    Ok(Some(GeometryCollection(parts)))
}
