//! Planar XY simplification for the PostGIS overloads. Only vertex
//! selection changes, so the stored SRS axis order can be used directly.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;

#[derive(Clone, Copy)]
enum Method {
    Distance { tolerance: f64, preserve: bool },
    Area(f64),
}

pub(super) fn evaluate(op: &str, values: &[Value]) -> Result<Value, QueryError> {
    check_cancelled()?;
    let tolerance = finite_option(op, &values[1])?;
    let method = if op == "ST_SIMPLIFYVW" {
        Method::Area(tolerance)
    } else {
        let preserve = match integer_option(&values[2], op)? {
            0 => false,
            1 => true,
            _ => {
                return Err(geo_err(
                    crate::error::catalog::ER_WRONG_ARGUMENTS,
                    format!("{op} expects preserveCollapsed to be 0 or 1"),
                ))
            }
        };
        Method::Distance {
            tolerance: tolerance.abs(),
            preserve,
        }
    };
    let _input = geometry_workspace(&values[..1], 6)?;
    let mut g = geom_value(&values[0], op)?;
    if !method.geometry(&mut g.geom)? {
        return Ok(Value::Null);
    }
    check_cancelled()?;
    geom_to_value(g)
}

fn retain<T>(
    items: &mut Vec<T>,
    mut keep: impl FnMut(&mut T) -> Result<bool, QueryError>,
) -> Result<bool, QueryError> {
    let mut error = None;
    let empty = items.is_empty();
    items.retain_mut(|item| {
        if error.is_some() {
            return true;
        }
        match keep(item) {
            Ok(v) => v,
            Err(e) => {
                error = Some(e);
                true
            }
        }
    });
    if let Some(e) = error {
        return Err(e);
    }
    Ok(empty || !items.is_empty())
}

impl Method {
    fn geometry(self, g: &mut Geom) -> Result<bool, QueryError> {
        check_cancelled()?;
        match g {
            Geom::Point(_) | Geom::MultiPoint(_) => Ok(true),
            Geom::LineString(line) => self.line(line),
            Geom::Polygon(p) => self.polygon(p),
            Geom::MultiLineString(lines) => retain(lines, |line| self.line(line)),
            Geom::MultiPolygon(polys) => retain(polys, |p| self.polygon(p)),
            Geom::GeometryCollection(items) => retain(items, |child| self.geometry(child)),
        }
    }
    fn line(self, line: &mut Vec<Coord>) -> Result<bool, QueryError> {
        if line.len() <= 2 {
            return Ok(true);
        }
        self.reduce(line, false)?;
        Ok(!matches!(
            self,
            Self::Distance {
                preserve: false,
                ..
            }
        ) || line.len() != 2
            || line[0] != line[1])
    }
    fn polygon(self, p: &mut Vec<Vec<Coord>>) -> Result<bool, QueryError> {
        if p.is_empty() {
            return Ok(true);
        }
        self.reduce(&mut p[0], true)?;
        if p[0].len() < 4 {
            return Ok(false);
        }
        for ring in &mut p[1..] {
            self.reduce(ring, false)?;
        }
        p.retain(|r| r.len() >= 4);
        Ok(true)
    }
    fn reduce(self, points: &mut Vec<Coord>, exterior: bool) -> Result<(), QueryError> {
        check_cancelled()?;
        let minimum = if exterior
            && !matches!(
                self,
                Self::Distance {
                    preserve: false,
                    ..
                }
            ) {
            4
        } else {
            2
        };
        if points.len() <= minimum {
            return Ok(());
        }
        let mut charge = ScopedCharge::new(0);
        match self {
            Self::Distance { tolerance, .. } => {
                charge.add(points.len().saturating_mul(size_of::<(usize, usize)>() + 1))?;
                douglas_peucker(points, minimum, tolerance)
            }
            Self::Area(t) if t > 0. => {
                charge.add(
                    points
                        .len()
                        .saturating_mul(size_of::<Vertex>() + size_of::<usize>()),
                )?;
                effective_area(points, minimum, t)
            }
            _ => Ok(()),
        }
    }
}

// Compare all distances to this segment in the same squared units.
// Normalizing the segment can break a tie between an endpoint distance
// and a perpendicular distance, selecting a different first vertex.
fn split_vertex(p: &[Coord], threshold: f64) -> Result<Option<usize>, QueryError> {
    let a = p[0];
    let b = p[p.len() - 1];
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len2 = dx * dx + dy * dy;
    let scale = if a == b { 1.0 } else { len2 };
    let limit = if threshold < 0. {
        -1.
    } else {
        threshold * threshold * scale
    };
    let mut best = limit;
    let mut split = None;
    for (i, &v) in p.iter().enumerate().take(p.len() - 1).skip(1) {
        if i % 4096 == 0 {
            check_cancelled()?;
        }
        let x = v.x - a.x;
        let y = v.y - a.y;
        let dot = x * dx + y * dy;
        let score = if dot <= 0. {
            (x * x + y * y) * scale
        } else if dot >= len2 {
            ((v.x - b.x).powi(2) + (v.y - b.y).powi(2)) * scale
        } else {
            (x * dy - y * dx).powi(2)
        };
        if !score.is_finite()
            || !limit.is_finite()
            || scale == 0.
            || (limit == 0. && threshold > 0.)
        {
            // Extreme exponents need the scaled geometry kernel. Recompute
            // this segment in one unit system, including earlier candidates.
            let mut max = threshold;
            let mut index = None;
            for (k, &point) in p.iter().enumerate().take(p.len() - 1).skip(1) {
                if k % 4096 == 0 {
                    check_cancelled()?;
                }
                let distance = algo::point_seg_dist(point, a, b);
                if distance > max {
                    index = Some(k);
                    max = distance;
                }
            }
            return Ok(index);
        }
        if score > best {
            best = score;
            split = Some(i);
        }
    }
    Ok(split)
}

fn douglas_peucker(p: &mut Vec<Coord>, minimum: usize, tolerance: f64) -> Result<(), QueryError> {
    let last = p.len() - 1;
    let mut keep = vec![false; p.len()];
    keep[0] = true;
    keep[last] = true;
    if tolerance == 0. && minimum == 2 {
        let mut prev = 0;
        for i in 1..last {
            if i % 4096 == 0 {
                check_cancelled()?;
            }
            if p[prev] == p[i + 1] || !algo::on_segment(p[i], p[prev], p[i + 1]) {
                keep[i] = true;
                prev = i;
            }
        }
    } else {
        let mut count = 2;
        let mut stack = vec![(0, last)];
        while let Some((lo, hi)) = stack.pop() {
            check_cancelled()?;
            let threshold = if count < minimum { -1. } else { tolerance };
            if let Some(offset) = split_vertex(&p[lo..=hi], threshold)? {
                let i = lo + offset;
                keep[i] = true;
                count += 1;
                if hi > i + 1 {
                    stack.push((i, hi));
                }
                if i > lo + 1 {
                    stack.push((lo, i));
                }
            }
        }
    }
    let mut mask = keep.into_iter();
    p.retain(|_| mask.next().unwrap());
    Ok(())
}

// Indexed min heap over a linked sequence. Changing either neighbour
// updates its existing heap slot instead of accumulating stale entries.
struct Vertex {
    prev: usize,
    next: usize,
    slot: usize,
    area: f64,
}
const REMOVED: usize = usize::MAX;

fn area(a: Coord, b: Coord, c: Coord) -> f64 {
    let cross = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    if cross.is_nan() {
        f64::INFINITY
    } else {
        cross.abs() * 0.5
    }
}

fn repair(heap: &mut [usize], nodes: &mut [Vertex], mut pos: usize) {
    let id = heap[pos];
    let score = nodes[id].area;
    while pos > 0 {
        let parent = (pos - 1) / 2;
        if nodes[heap[parent]].area <= score {
            break;
        }
        heap[pos] = heap[parent];
        nodes[heap[pos]].slot = pos;
        pos = parent;
    }
    while 2 * pos + 1 < heap.len() {
        let mut child = 2 * pos + 1;
        if child + 1 < heap.len() && nodes[heap[child + 1]].area < nodes[heap[child]].area {
            child += 1;
        }
        if nodes[heap[child]].area >= score {
            break;
        }
        heap[pos] = heap[child];
        nodes[heap[pos]].slot = pos;
        pos = child;
    }
    heap[pos] = id;
    nodes[id].slot = pos;
}

fn effective_area(p: &mut Vec<Coord>, minimum: usize, t: f64) -> Result<(), QueryError> {
    let last = p.len() - 1;
    let mut nodes = Vec::with_capacity(p.len());
    for i in 0..=last {
        if i % 4096 == 0 {
            check_cancelled()?;
        }
        let area = if i == 0 || i == last {
            f64::INFINITY
        } else {
            area(p[i - 1], p[i], p[i + 1])
        };
        nodes.push(Vertex {
            prev: i.saturating_sub(1),
            next: i + 1,
            slot: 0,
            area,
        });
    }
    let mut heap: Vec<_> = (0..=last).collect();
    heap.sort_unstable_by(|&a, &b| nodes[a].area.total_cmp(&nodes[b].area).then(a.cmp(&b)));
    for (slot, &i) in heap.iter().enumerate() {
        nodes[i].slot = slot;
    }
    while heap.len() > minimum {
        if heap.len() % 1024 == 0 {
            check_cancelled()?;
        }
        let floor = nodes[heap[0]].area;
        if floor >= t {
            break;
        }
        let i = heap.swap_remove(0);
        nodes[i].slot = REMOVED;
        repair(&mut heap, &mut nodes, 0);
        let (a, b) = (nodes[i].prev, nodes[i].next);
        nodes[a].next = b;
        nodes[b].prev = a;
        for j in [a, b] {
            if j == 0 || j == last {
                continue;
            }
            nodes[j].area = area(p[nodes[j].prev], p[j], p[nodes[j].next]).max(floor);
            let pos = nodes[j].slot;
            repair(&mut heap, &mut nodes, pos);
        }
    }
    let mut mask = nodes.into_iter();
    p.retain(|_| mask.next().unwrap().slot != REMOVED);
    Ok(())
}
