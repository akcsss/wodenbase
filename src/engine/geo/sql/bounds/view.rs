//! Drop vertices outside the viewing rectangle without introducing
//! intersection coordinates. This is a renderer aid, not index pruning.
use super::*;
use crate::engine::cancel::check_cancelled;

const BEFORE: u8 = 1;
const ON: u8 = 2;
const AFTER: u8 = 4;

fn outside(p: Coord, b: Mbr) -> u8 {
    u8::from(p.x < b.minx)
        | u8::from(p.x > b.maxx) << 1
        | u8::from(p.y < b.miny) << 2
        | u8::from(p.y > b.maxy) << 3
}

// Classify a segment's intersection with the line supporting an edge.
// Compare products to avoid rounding a computed intersection coordinate.
// Edge intervals are half-open so a corner is counted only once.
fn crossing(a: Coord, b: Coord, level: f64, low: f64, high: f64) -> u8 {
    if a.y == b.y || level < a.y.min(b.y) || level > a.y.max(b.y) {
        return 0;
    }
    let dy = b.y - a.y;
    let offset = (b.x - a.x) * (level - a.y) * dy.signum();
    let left = (low - a.x) * dy.abs();
    let right = (high - a.x) * dy.abs();
    if !offset.is_finite() || !left.is_finite() || !right.is_finite() {
        return ON;
    }
    if offset < left {
        BEFORE
    } else if offset < right {
        ON
    } else {
        AFTER
    }
}

fn edges(a: Coord, c: Coord, b: Mbr) -> [u8; 4] {
    let flip = |p: Coord| Coord { x: p.y, y: p.x };
    [
        crossing(a, c, b.miny, b.minx, b.maxx),
        crossing(a, c, b.maxy, b.minx, b.maxx),
        crossing(flip(a), flip(c), b.minx, b.miny, b.maxy),
        crossing(flip(a), flip(c), b.maxx, b.miny, b.maxy),
    ]
}

fn bypass(a: Coord, p: Coord, c: Coord, b: Mbr) -> bool {
    // The two original segments and their shortcut must all miss the
    // window on the same side along at least one of its axes.
    let mut mask = [0u8; 2];
    for (s, t) in [(a, p), (p, c), (a, c)] {
        let [bottom, top, left, right] = edges(s, t, b);
        mask[0] |= bottom | top;
        mask[1] |= left | right;
    }
    (mask[0] | mask[1]) & ON == 0 && mask.iter().any(|&m| m == BEFORE || m == AFTER)
}

fn filter(v: &mut Vec<Coord>, ring: bool, b: Mbr, hint: bool) -> ResultOf<()> {
    let min = if ring { 4 } else { 2 };
    if v.len() < min {
        v.clear();
        return Ok(());
    }
    let n = v.len() - usize::from(ring);
    let mut previous = if ring { v[n - 1] } else { v[0] };
    let mut written = 0;
    let mut shared_side = u8::MAX;
    let mut visible = false;
    for i in 0..n {
        if i % 2048 == 0 {
            check_cancelled()?;
        }
        let p = v[i];
        let next = if i + 1 < n {
            v[i + 1]
        } else if ring {
            v[0]
        } else {
            p
        };
        let side = outside(p, b);
        if side != 0 {
            let before = outside(previous, b);
            let after = outside(next, b);
            if side & before & after != 0
                || hint && before != 0 && after != 0 && bypass(previous, p, next, b)
            {
                continue;
            }
        }
        shared_side &= side;
        visible |= side == 0;
        v[written] = p;
        written += 1;
        previous = p;
    }
    v.truncate(written);
    if ring && written > 0 {
        v.push(v[0]);
    }
    if v.len() < min || shared_side != 0 {
        v.clear();
    } else if hint && ring && !visible {
        // A ring around the entire window must survive even if none of
        // its segments touch the window. Test containment by ray parity.
        let mut inside = false;
        for (i, pair) in v.windows(2).enumerate() {
            if i % 2048 == 0 {
                check_cancelled()?;
            }
            let hit = edges(pair[0], pair[1], b);
            if hit.contains(&ON) {
                return Ok(());
            }
            inside ^= hit[0] == BEFORE;
        }
        if !inside {
            v.clear();
        }
    }
    Ok(())
}

fn polygon(rings: &mut Vec<Vec<Coord>>, b: Mbr, hint: bool) -> ResultOf<()> {
    for (i, ring) in rings.iter_mut().enumerate() {
        filter(ring, true, b, hint)?;
        if i == 0 && ring.is_empty() {
            rings.clear();
            return Ok(());
        }
    }
    rings.retain(|r| !r.is_empty());
    Ok(())
}

pub(super) fn reduce(g: &mut Geom, b: Mbr, hint: bool) -> ResultOf<()> {
    if measures::shell_bounds(g).is_none_or(|m| b.contains(&m)) {
        return Ok(());
    }
    match g {
        LineString(v) => filter(v, false, b, hint)?,
        Polygon(rings) => polygon(rings, b, hint)?,
        MultiLineString(lines) => {
            for line in &mut *lines {
                filter(line, false, b, hint)?;
            }
            lines.retain(|l| !l.is_empty());
        }
        MultiPolygon(polys) => {
            for p in &mut *polys {
                polygon(p, b, hint)?;
            }
            polys.retain(|p| !p.is_empty());
        }
        Point(_) | MultiPoint(_) | GeometryCollection(_) => {}
    }
    Ok(())
}
