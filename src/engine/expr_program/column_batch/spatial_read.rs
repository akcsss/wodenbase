//! Read canonical XY points directly from geometry columns. Speculative
//! evaluation never emits diagnostics. Invalid lanes, coercions, other WKB
//! layouts and non-point shapes retain the ordered scalar evaluator.
use super::*;
use crate::engine::geo::{
    canonical_point,
    sql::{geographic_limits, CoordinateEdit},
    srs,
    types::Coord,
};
use smallvec::SmallVec;

fn spatial(node: &ExprNode) -> Option<(&'static str, &[ExprNode])> {
    let ExprNode::Function {
        kernel: FunctionKernel::Spatial(spec),
        args,
        ..
    } = node
    else {
        return None;
    };
    Some((spec.canonical_id, args))
}

fn number(node: &ExprNode) -> Option<f64> {
    fn read(v: &Value) -> Option<f64> {
        // Text coercion can issue a warning. Only bind typed numeric values.
        if !matches!(
            v,
            Value::Int(_)
                | Value::UInt(_)
                | Value::Float(_)
                | Value::Double(_)
                | Value::DecimalCompact(..)
                | Value::Decimal128(..)
                | Value::Decimal(_)
        ) {
            return None;
        }
        let n = crate::engine::expr::numeric(v).ok()?;
        n.is_finite().then_some(n)
    }
    match node {
        ExprNode::Const(v) => read(v),
        ExprNode::Placeholder(i) => crate::engine::params::with_current_param(*i, |v| read(v?)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Other {
    Column(usize),
    Point(u32, Coord),
}

impl Other {
    fn bind(n: &ExprNode, schema: &BatchSchema) -> Option<Self> {
        match n {
            ExprNode::Column(i) if schema.fields().get(*i)?.column_type == ColumnType::Geometry => {
                Some(Self::Column(*i))
            }
            ExprNode::Const(Value::Geometry(bytes)) => {
                let (id, p) = canonical_point(bytes)?;
                Some(Self::Point(id, p))
            }
            _ => {
                let ("POINT", [x, y]) = spatial(n)? else {
                    return None;
                };
                Some(Self::Point(
                    0,
                    Coord {
                        x: number(x)?,
                        y: number(y)?,
                    },
                ))
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Output {
    Geometry,
    Axis(&'static str),
    Distance(Other),
    Within(Other, f64),
}

pub(super) struct SpatialRead {
    column: usize,
    // Stored from outer to inner. Never multiply matrices together:
    // each stage has its own rounding, overflow and geographic bounds.
    edits: SmallVec<[CoordinateEdit; 4]>,
    output: Output,
}

#[derive(Clone, Copy)]
struct Axes {
    latitude_first: bool,
    limits: Option<(f64, f64)>,
}
impl Axes {
    fn lookup(id: u32) -> Option<Self> {
        let s = srs::find(id).ok()??;
        let geographic = s.kind == srs::SrsKind::Geographic;
        Some(Self {
            latitude_first: geographic && matches!(s.axis_order, srs::AxisOrder::LatLong),
            limits: geographic.then(|| geographic_limits(s)),
        })
    }
    fn valid(self, p: Coord) -> bool {
        self.limits
            .is_none_or(|(x, y)| p.x.abs() <= x && p.y.abs() <= y)
    }
}

fn point_at(col: &ColumnVector, row: usize) -> Option<(u32, Coord)> {
    let ColumnVector::Geometry { offsets, data, .. } = col else {
        return None;
    };
    canonical_point(data.get(*offsets.get(row)? as usize..*offsets.get(row + 1)? as usize)?)
}

impl SpatialRead {
    pub(super) fn bind(node: &ExprNode, schema: &BatchSchema) -> Option<Self> {
        let (op, args) = spatial(node)?;
        let (mut input, output) = match (op, args) {
            ("ST_X" | "ST_Y" | "ST_LONGITUDE" | "ST_LATITUDE", [g]) => (g, Output::Axis(op)),
            ("ST_DISTANCE", [a, b]) | ("ST_DWITHIN", [a, b, _]) => {
                // Distance and a symmetric radius test permit either order.
                let (g, other) = match (Other::bind(a, schema), Other::bind(b, schema)) {
                    (Some(p @ Other::Point(..)), _) => (b, p),
                    (_, Some(right)) => (a, right),
                    (Some(left), None) => (b, left),
                    _ => return None,
                };
                if args.len() == 3 {
                    let radius = number(&args[2])?;
                    if radius < 0. {
                        return None;
                    }
                    (g, Output::Within(other, radius))
                } else {
                    (g, Output::Distance(other))
                }
            }
            _ => (node, Output::Geometry),
        };
        let mut edits = SmallVec::<[CoordinateEdit; 4]>::new();
        while let Some((op, args)) = spatial(input) {
            if edits.len() == edits.inline_size() {
                return None;
            }
            let (g, params) = args.split_first()?;
            match (op, params.len()) {
                ("ST_AFFINE", 6)
                | ("ST_TRANSLATE" | "ST_SCALE", 2)
                | ("ST_TRANSSCALE", 4)
                | ("ST_ROTATE", 1 | 3)
                | ("ST_ROTATEZ", 1) => {}
                _ => return None,
            }
            let mut values = SmallVec::<[Value; 6]>::new();
            for arg in params {
                values.push(Value::Double(number(arg)?));
            }
            edits.push(CoordinateEdit::bind(op, &values).ok()??);
            input = g;
        }
        let ExprNode::Column(column) = input else {
            return None;
        };
        if schema.fields().get(*column)?.column_type != ColumnType::Geometry {
            return None;
        }
        Some(Self {
            column: *column,
            edits,
            output,
        })
    }

    pub(super) fn contract(&self) -> Contract {
        Contract {
            domain: match self.output {
                Output::Geometry => Domain::Geometry,
                Output::Within(..) => Domain::Integer(0, 1),
                _ => Domain::Approximate,
            },
            // Invalid geometry and overflow are observable in row order.
            parallel: false,
        }
    }

    pub(super) fn workspace(&self, batch: &Batch) -> Option<(usize, usize)> {
        let width = if matches!(self.output, Output::Geometry) {
            30
        } else {
            9
        };
        let size = batch.num_rows().checked_mul(width)?.checked_add(128)?;
        Some((size, size))
    }

    fn visit(
        &self,
        batch: &Batch,
        mut emit: impl FnMut(usize, u32, Coord, Axes) -> Option<()>,
    ) -> Option<()> {
        let column = batch.columns().get(self.column)?;
        let mut last = None;
        let mut read = |row: usize| -> Option<(u32, Coord, Axes)> {
            let (id, mut p) = point_at(column, row)?;
            let axes = match last {
                Some((previous, axes)) if previous == id => axes,
                _ => {
                    let axes = Axes::lookup(id)?;
                    last = Some((id, axes));
                    axes
                }
            };
            if !axes.valid(p) {
                return None;
            }
            for edit in self.edits.iter().rev() {
                if !edit.apply(&mut p) || !axes.valid(p) {
                    return None;
                }
            }
            Some((id, p, axes))
        };

        for (ordinal, row) in batch.visible_indices().enumerate() {
            if ordinal & crate::engine::cancel::SCALAR_ROW_CANCEL_MASK == 0 {
                crate::engine::cancel::check_cancelled().ok()?;
            }
            if !column.is_null(row) {
                let (id, p, axes) = read(row)?;
                emit(row, id, p, axes)?;
            }
        }
        Some(())
    }

    fn distances(
        &self,
        batch: &Batch,
        other: Other,
        mut emit: impl FnMut(usize, f64),
    ) -> Option<()> {
        self.visit(batch, |row, id, p, axes| {
            let (other_id, q) = match other {
                Other::Column(i) => {
                    let rhs = batch.columns().get(i)?;
                    if rhs.is_null(row) {
                        return Some(());
                    }
                    point_at(rhs, row)?
                }
                Other::Point(id, p) => (id, p),
            };
            if id != other_id || axes.limits.is_some() {
                return None;
            }
            emit(row, wodenbase_geo::algo::coord_dist(p, q));
            Some(())
        })
    }

    pub(super) fn evaluate(&self, batch: &Batch) -> Option<ColumnVector> {
        let rows = batch.num_rows();
        let mut valid = Bitmap::new_all_invalid(rows);
        match self.output {
            Output::Geometry => {
                // Preserve physical alignment for duplicates and out-of-order selections.
                let size = rows.checked_mul(25)?;
                u32::try_from(size).ok()?;
                let mut data = vec![0; size];
                self.visit(batch, |row, id, p, _| {
                    crate::engine::geo::encode_canonical_point(&mut data[row * 25..][..25], id, p);
                    valid.set_true(row);
                    Some(())
                })?;
                let offsets = (0..=rows).map(|i| (i * 25) as u32).collect();
                Some(ColumnVector::Geometry {
                    data,
                    offsets,
                    nulls: Some(valid),
                })
            }
            Output::Axis(axis) => {
                let mut data = vec![0.; rows];
                self.visit(batch, |row, _, p, axes| {
                    data[row] = match axis {
                        "ST_X" => {
                            if axes.latitude_first {
                                p.y
                            } else {
                                p.x
                            }
                        }
                        "ST_Y" => {
                            if axes.latitude_first {
                                p.x
                            } else {
                                p.y
                            }
                        }
                        "ST_LATITUDE" if axes.limits.is_some() => p.y,
                        "ST_LONGITUDE" if axes.limits.is_some() => p.x,
                        _ => return None,
                    };
                    valid.set_true(row);
                    Some(())
                })?;
                Some(ColumnVector::F64 {
                    data,
                    nulls: Some(valid),
                })
            }
            Output::Within(other, r) => {
                let mut data = vec![0; rows];
                self.distances(batch, other, |i, d| {
                    data[i] = i64::from(d <= r);
                    valid.set_true(i);
                })?;
                Some(ColumnVector::I64 {
                    data,
                    nulls: Some(valid),
                })
            }
            Output::Distance(other) => {
                let mut data = vec![0.; rows];
                self.distances(batch, other, |i, d| {
                    data[i] = d;
                    valid.set_true(i);
                })?;
                Some(ColumnVector::F64 {
                    data,
                    nulls: Some(valid),
                })
            }
        }
    }
}
