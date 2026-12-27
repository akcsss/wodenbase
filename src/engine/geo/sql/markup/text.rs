use super::*;

pub(super) fn svg(g: &Geom, relative: bool, digits: i32) -> ResultOf<Value> {
    let mut out = Output::new(digits);
    let scale = 10f64.powi(digits.clamp(0, 308));
    svg_part(&mut out, g, relative, scale)?;
    out.finish()
}

fn svg_part(out: &mut Output, g: &Geom, rel: bool, scale: f64) -> ResultOf<()> {
    let point = |out: &mut Output, p: Coord| -> ResultOf<()> {
        out.push(if rel { "x=\"" } else { "cx=\"" })?;
        out.number(p.x)?;
        out.push(if rel { "\" y=\"" } else { "\" cy=\"" })?;
        out.number(-p.y)?;
        out.push("\"")
    };
    let line = |out: &mut Output, line: &[Coord], ring: bool| -> ResultOf<()> {
        let round = |x: f64| {
            if rel && (x * scale).is_finite() {
                (x * scale).round() / scale
            } else {
                x
            }
        };
        let mut prev = Coord { x: 0., y: 0. };
        let end = line.len().saturating_sub(usize::from(ring));
        for (i, p) in line[..end].iter().enumerate() {
            if i % 2048 == 0 {
                check_cancelled()?;
            }
            out.push(match i {
                0 => "M ",
                1 if rel => " l ",
                1 => " L ",
                _ => " ",
            })?;
            let x = round(p.x);
            let y = round(p.y);
            let dx = x - prev.x;
            let dy = y - prev.y;
            out.number(dx)?;
            out.push(" ")?;
            out.number(-dy)?;
            if rel {
                // Accumulate the emitted offsets. Simply copying the target
                // loses the previous addition's rounding at high precision.
                prev.x += dx;
                prev.y += dy;
            }
        }
        if ring && end > 0 {
            out.push(if rel { " z" } else { " Z" })?;
        }
        Ok(())
    };
    match g {
        Point(p) => point(out, *p)?,
        MultiPoint(ps) => {
            for (i, p) in ps.iter().enumerate() {
                if i % 2048 == 0 {
                    check_cancelled()?;
                }
                if i > 0 {
                    out.push(",")?;
                }
                point(out, *p)?;
            }
        }
        LineString(v) => line(out, v, false)?,
        MultiLineString(lines) | Polygon(lines) => {
            for (i, v) in lines.iter().enumerate() {
                if i > 0 {
                    out.push(" ")?;
                }
                line(out, v, matches!(g, Polygon(_)))?;
            }
        }
        MultiPolygon(ps) => {
            for (i, v) in ps.iter().flatten().enumerate() {
                if i > 0 {
                    out.push(" ")?;
                }
                line(out, v, true)?;
            }
        }
        GeometryCollection(parts) => {
            for (i, child) in parts.iter().filter(|p| !p.is_empty()).enumerate() {
                if i > 0 {
                    out.push(";")?;
                }
                svg_part(out, child, rel, scale)?;
            }
        }
    }
    Ok(())
}

// Parse the template once for both axes. Width is the total minimum
// field width, including the sign and any fractional digits.
enum Token<'a> {
    Literal(&'a str),
    Field(usize, usize, usize),
    Compass,
}
pub(super) fn latlon(g: &Geom, fmt: Option<&Value>) -> ResultOf<Value> {
    let Point(p) = g else {
        return Err(bad("ST_AsLatLonText requires a point"));
    };
    let template = match fmt.map(|v| string(v, "ST_AsLatLonText")).transpose()? {
        None | Some("") => "D°M'S.SSS\"C",
        Some(s) => s,
    };
    let invalid = || {
        bad("Invalid ST_AsLatLonText template. Use D, optional M and S, and optional C once each")
    };
    let mut tokens = Vec::new();
    let mut fields = [None; 3];
    let mut compass = false;
    let mut rest = template;
    while !rest.is_empty() {
        match rest.as_bytes()[0] {
            b'C' => {
                if compass {
                    return Err(invalid());
                }
                compass = true;
                tokens.push(Token::Compass);
                rest = &rest[1..];
            }
            k @ (b'D' | b'M' | b'S') => {
                let axis = match k {
                    b'D' => 0,
                    b'M' => 1,
                    _ => 2,
                };
                let run = |s: &str| s.as_bytes().iter().take_while(|&&b| b == k).count();
                let width = run(rest);
                rest = &rest[width..];
                let mut places = 0;
                if let Some(after) = rest.strip_prefix('.') {
                    places = run(after);
                    rest = &after[places..];
                }
                if places > 64 || fields[axis].replace(places).is_some() {
                    return Err(invalid());
                }
                tokens.push(Token::Field(axis, width, places));
            }
            _ => {
                let n = rest.find(['D', 'M', 'S', 'C']).unwrap_or(rest.len());
                tokens.push(Token::Literal(&rest[..n]));
                rest = &rest[n..];
            }
        }
    }
    if fields[0].is_none() || fields[2].is_some() && fields[1].is_none() {
        return Err(invalid());
    }
    // Crossing a pole reflects latitude and moves longitude by 180 degrees.
    let mut lat = p.y % 360.;
    let mut lon = p.x;
    if lat > 270. {
        lat -= 360.;
    } else if lat < -270. {
        lat += 360.;
    }
    if lat.abs() > 90. {
        lat = 180_f64.copysign(lat) - lat;
        lon += 180.;
    }
    lon %= 360.;
    if lon > 180. {
        lon -= 360.;
    } else if lon < -180. {
        lon += 360.;
    }
    let mut out = Output::new(0);
    for (angle, positive, negative) in [(lat, "N", "S"), (lon, "E", "W")] {
        if positive == "E" {
            out.push(" ")?;
        }
        let minus = angle < 0.;
        let mut d = if minus { -angle } else { angle };
        let mut m = 0.;
        let mut s = 0.;
        if fields[1].is_some() {
            m = (d.fract() * 60.).copysign(d);
            d = d.trunc();
            if let Some(places) = fields[2] {
                s = (m.fract() * 60.).copysign(m);
                m = m.trunc();
                if (s * 10f64.powi(places as i32)).round() >= 60. * 10f64.powi(places as i32) {
                    s = 0.;
                    m += 1.;
                    if m >= 60. {
                        m = 0.;
                        d += 1.;
                    }
                }
            }
        }
        if !compass && minus {
            d = -d;
        }
        for token in &tokens {
            match *token {
                Token::Literal(s) => out.push(s)?,
                Token::Compass => out.push(if minus { negative } else { positive })?,
                Token::Field(k, width, places) => {
                    let value = [d, m, s][k];
                    out.reserve(width)?;
                    out.push(&format!("{value:width$.places$}"))?;
                }
            }
        }
    }
    out.finish()
}
