//! Conservative R-tree windows for planar and WGS84 distance. Keep the original
//! filter and TopK above the scan. A probe is never a cached parameter value.
use super::*;
use crate::engine::geo::{
    sql::{geom_value, GeographicMetric},
    srs::{find, SrsKind},
    types::Geom,
    Mbr,
};

fn scalar(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_)
    )
}

pub(crate) fn arguments(expr: &Expr) -> Option<(&str, &Expr, SpatialMetric)> {
    let Expr::Function { name, args, .. } = expr else {
        return None;
    };
    if args.len() != 2 {
        return None;
    }
    let metric = if name.eq_ignore_ascii_case("ST_DISTANCE") {
        SpatialMetric::Minimum
    } else if name.eq_ignore_ascii_case("ST_MAXDISTANCE") {
        SpatialMetric::Maximum
    } else {
        SpatialMetric::Geographic(GeographicMetric::for_distance(name)?)
    };
    operands(args).map(|(col, e)| (col, e, metric))
}

fn operands(args: &[Expr]) -> Option<(&str, &Expr)> {
    let (column, center) = if let Some(name) = expr_column_name(&args[0]) {
        (name, &args[1])
    } else {
        (expr_column_name(&args[1])?, &args[0])
    };
    probe_expression(center).then_some((column, center))
}

// ORDER BY can retain a unary minus even when WHERE folds the same
// coordinate. Keep this allowance local to the constructor arguments,
// never to the projection, filter or radius safety checks.
fn coordinate(expr: &Expr) -> bool {
    scalar(expr) || matches!(expr, Expr::Unary {op: UnaryOp::Neg, expr} if scalar(expr))
}

fn probe_expression(expr: &Expr) -> bool {
    let Expr::Function { name, args, .. } = expr else {
        return scalar(expr);
    };
    match name.to_ascii_uppercase().as_str() {
        "ST_POINT" => matches!(args.len(), 2 | 3) && args.iter().all(coordinate),
        "POINT" | "ST_MAKEPOINT" => args.len() == 2 && args.iter().all(coordinate),
        "ST_MAKEENVELOPE" => match args.len() {
            2 => args.iter().all(probe_expression),
            4 | 5 => args.iter().all(coordinate),
            _ => false,
        },
        "ST_SRID" | "ST_SETSRID" => {
            args.len() == 2 && scalar(&args[1]) && probe_expression(&args[0])
        }
        "ST_AFFINE" | "ST_TRANSLATE" | "ST_TRANSSCALE" | "ST_ROTATEZ" | "ST_LINEEXTEND"
        | "ST_REMOVEPOINT" | "ST_SWAPORDINATES" => {
            args.first().is_some_and(probe_expression) && args[1..].iter().all(coordinate)
        }
        "ST_ROTATE" | "ST_SCALE" | "ST_ADDPOINT" | "ST_SETPOINT" | "ST_SCROLL" => {
            args.first().is_some_and(probe_expression)
                && args[1..]
                    .iter()
                    .all(|e| coordinate(e) || probe_expression(e))
        }
        "ST_FLIPCOORDINATES"
        | "ST_SWAPXY"
        | "ST_LINEFROMMULTIPOINT"
        | "ST_FORCEPOLYGONCW"
        | "ST_FORCEPOLYGONCCW"
        | "ST_FORCERHR" => args.len() == 1 && probe_expression(&args[0]),
        "ST_EXPAND" => {
            (2..=3).contains(&args.len())
                && args[1..].iter().all(coordinate)
                && probe_expression(&args[0])
        }
        "ST_GEOMFROMTWKB" | "ST_GEOMFROMEWKT" | "ST_GEOMFROMEWKB" | "ST_GEOMFROMTEXT"
        | "ST_POINTFROMTEXT" | "ST_GEOMFROMWKB" | "ST_POINTFROMWKB" => args.iter().all(scalar),
        _ => false,
    }
}

fn planar_srid(table: &TableSchema, column: &str) -> Option<u32> {
    let col = &table.columns[table.column_index(column).ok()?];
    let DataTypeKind::Geometry { srid: Some(id), .. } = col.data_type else {
        return None;
    };
    (!col.nullable && find(id).ok()??.kind != SrsKind::Geographic).then_some(id)
}

// Invalid/NULL operands go back to the original expression, preserving
// deferred errors for empty inputs.
pub(crate) fn probe(
    table: &TableSchema,
    index: &IndexSchema,
    expr: &Expr,
    geographic: bool,
) -> Option<Geom> {
    let srid = if geographic {
        4326
    } else {
        planar_srid(table, index.columns.first()?)?
    };
    let value = crate::engine::expr::eval_expr_legacy(expr, table, &[]).ok()?;
    let geometry = geom_value(&value, "ST_DISTANCE").ok()?;
    (srid == geometry.srid).then_some(geometry.geom)
}

pub(crate) fn radius(table: &TableSchema, expr: &Expr) -> Option<f64> {
    let value = crate::engine::expr::eval_expr_legacy(expr, table, &[]).ok()?;
    radius_value(&value)
}
pub(crate) fn radius_value(value: &Value) -> Option<f64> {
    if !matches!(
        value,
        Value::Int(_)
            | Value::UInt(_)
            | Value::Float(_)
            | Value::Double(_)
            | Value::Decimal(_)
            | Value::DecimalCompact(..)
            | Value::Decimal128(..)
            | Value::DecimalWide(_)
    ) {
        return None;
    }
    let r = crate::engine::expr::numeric(value).ok()?;
    (r.is_finite() && r >= 0.).then_some(r)
}

pub(crate) fn window(p: Mbr, r: f64, maximum: bool) -> Option<Mbr> {
    // Expand the complete probe envelope, with slack for rounded differences, segment
    // projection and cancellation in center +/- radius. Never round inward.
    let scale = p
        .minx
        .abs()
        .max(p.miny.abs())
        .max(p.maxx.abs())
        .max(p.maxy.abs())
        .max(r)
        .max(f64::MIN_POSITIVE);
    let pad = scale * (32. * f64::EPSILON);
    let lo = |x: f64| (x - r - pad).next_down();
    let hi = |x: f64| (x + r + pad).next_up();
    // For maximum distance every candidate vertex must be within r
    // of every probe vertex. Intersect their axis intervals. If they
    // are disjoint no candidate can match; a singleton is conservative
    // and keeps the storage window valid for the residual recheck.
    let bounds = if maximum {
        let x = lo(p.maxx);
        let y = lo(p.maxy);
        [x, y, hi(p.minx).max(x), hi(p.miny).max(y)]
    } else {
        [lo(p.minx), lo(p.miny), hi(p.maxx), hi(p.maxy)]
    };
    bounds
        .iter()
        .all(|v| v.is_finite())
        .then(|| Mbr::new(bounds[0], bounds[1], bounds[2], bounds[3]))
}

pub(crate) fn bind_radius(
    table: &TableSchema,
    index: &IndexSchema,
    center: &Expr,
    limit: &Expr,
    maximum: bool,
) -> Option<(Geom, f64, Mbr)> {
    let p = probe(table, index, center, false)?;
    let r = radius(table, limit)?;
    let bounds = window(p.mbr()?, r, maximum)?;
    Some((p, r, bounds))
}

pub(crate) struct Bound<'a> {
    pub name: &'static str,
    pub args: &'a [Expr],
    pub limit: &'a Expr,
    pub inclusive: bool,
}

impl Bound<'_> {
    pub(crate) fn metric(&self) -> SpatialMetric {
        match self.name {
            "ST_MAXDISTANCE" => SpatialMetric::Maximum,
            "ST_DISTANCESPHERE" | "ST_INTERSECTSSPHEROID" => {
                SpatialMetric::Geographic(GeographicMetric::Sphere)
            }
            "ST_DISTANCESPHEROID" | "ST_DWITHINSPHEROID" => {
                SpatialMetric::Geographic(GeographicMetric::Spheroid)
            }
            _ => SpatialMetric::Minimum,
        }
    }
}

pub(crate) fn bound(expr: &Expr) -> Option<Bound<'_>> {
    if let Expr::Function { name, args, .. } = expr {
        if args.len() == 2 && name.eq_ignore_ascii_case("ST_INTERSECTSSPHEROID") {
            static R: std::sync::OnceLock<Expr> = std::sync::OnceLock::new();
            return Some(Bound {
                name: "ST_INTERSECTSSPHEROID",
                args,
                limit: R.get_or_init(|| Expr::BoundValue(Value::Double(0.00001))),
                inclusive: true,
            });
        }
        if (name.eq_ignore_ascii_case("ST_DWITHIN")
            || name.eq_ignore_ascii_case("ST_DWITHINSPHEROID"))
            && args.len() == 3
            && (scalar(&args[2]) || expr_column_name(&args[2]).is_some())
        {
            return Some(Bound {
                name: if name.eq_ignore_ascii_case("ST_DWITHIN") {
                    "ST_DWITHIN"
                } else {
                    "ST_DWITHINSPHEROID"
                },
                args: &args[..2],
                limit: &args[2],
                inclusive: true,
            });
        }
    }
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    let (call, limit) = match op {
        BinaryOp::Lt | BinaryOp::LtEq => (left, right),
        BinaryOp::Gt | BinaryOp::GtEq => (right, left),
        _ => return None,
    };
    let Expr::Function { name, args, .. } = call.as_ref() else {
        return None;
    };
    if (!scalar(limit) && expr_column_name(limit).is_none())
        || !(name.eq_ignore_ascii_case("ST_DISTANCE")
            || name.eq_ignore_ascii_case("ST_MAXDISTANCE")
            || GeographicMetric::for_distance(name).is_some())
        || args.len() != 2
    {
        return None;
    }
    Some(Bound {
        name: if name.eq_ignore_ascii_case("ST_DISTANCE") {
            "ST_DISTANCE"
        } else if name.eq_ignore_ascii_case("ST_MAXDISTANCE") {
            "ST_MAXDISTANCE"
        } else if name.eq_ignore_ascii_case("ST_DISTANCESPHERE") {
            "ST_DISTANCESPHERE"
        } else {
            "ST_DISTANCESPHEROID"
        },
        args,
        limit,
        inclusive: matches!(op, BinaryOp::LtEq | BinaryOp::GtEq),
    })
}

pub(crate) fn geographic_predicate(name: &str) -> bool {
    matches!(
        name,
        "ST_DWITHINSPHEROID"
            | "ST_INTERSECTSSPHEROID"
            | "ST_DISTANCESPHEROID"
            | "ST_DISTANCESPHERE"
    )
}

pub(crate) fn comparison(expr: &Expr) -> Option<(&str, &Expr, Bound<'_>)> {
    let bound = bound(expr)?;
    if geographic_predicate(bound.name) || !scalar(bound.limit) {
        return None;
    }
    let (column, center) = operands(bound.args)?;
    Some((column, center, bound))
}

/// ON conjuncts that reference only the inner input may have been pushed
/// into its scan. Re-evaluating these on a subset of rows must not suppress
/// diagnostics or change the number of evaluations of a volatile expression.
pub(crate) fn safe_inner_filter(table: &TableSchema, expr: &Expr) -> bool {
    let Expr::Binary { left, op, right } = expr else {
        return false;
    };
    if *op == BinaryOp::And {
        return safe_inner_filter(table, left) && safe_inner_filter(table, right);
    }
    if !matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
    ) {
        return false;
    }
    let integer = |arg: &Expr| {
        if let Some(index) = expr_column_name(arg).and_then(|name| table.column_index(name).ok()) {
            let col = &table.columns[index];
            return col.data_type.is_integer() && col.generated_expr.is_none();
        }
        matches!(arg, Expr::Placeholder(i) if index_comparison_param_is_integer_domain(*i))
            || integer_literal_i128(arg).is_some()
            || matches!(arg, Expr::BoundValue(Value::Int(_) | Value::UInt(_)))
    };
    integer(left) && integer(right)
}

pub(crate) fn geographic_window(
    table: &TableSchema,
    index: &IndexSchema,
    center: &Expr,
    limit: &Expr,
) -> Option<crate::engine::geo::SearchWindow> {
    bind_geographic(table, index, center, limit).map(|(_, _, window)| window)
}

pub(crate) fn bind_geographic(
    table: &TableSchema,
    index: &IndexSchema,
    center: &Expr,
    limit: &Expr,
) -> Option<(Geom, f64, crate::engine::geo::SearchWindow)> {
    let v = crate::engine::expr::eval_expr_legacy(center, table, &[]).ok()?;
    let g = geom_value(&v, "ST_DWITHINSPHEROID").ok()?;
    if g.srid != 4326 {
        return None;
    }
    let col = &table.columns[table.column_index(index.columns.first()?).ok()?];
    let curved = !matches!(
        col.data_type,
        DataTypeKind::Geometry {
            subtype: crate::storage::schema::GeometrySubtype::Point,
            ..
        }
    );
    let r = radius(table, limit)?;
    let window = crate::engine::geo::SearchWindow::geographic(&g.geom, r, curved)?;
    Some((g.geom, r, window))
}

pub(super) fn range<'a>(
    db: &Database,
    table: &'a TableSchema,
    expr: &Expr,
    hints: &ScanHints<'_>,
) -> Option<(&'a IndexSchema, SpatialProbe, f64)> {
    let distance = bound(expr)?;
    if !scalar(distance.limit) {
        return None;
    }
    let (column, center) = operands(distance.args)?;
    let (limit, inclusive) = (distance.limit, distance.inclusive);
    let metric = distance.metric();
    let geographic = metric.geographic().is_some();
    if geographic {
        let meta = &table.columns[table.column_index(column).ok()?];
        if meta.nullable
            || !matches!(
                meta.data_type,
                DataTypeKind::Geometry {
                    srid: Some(4326),
                    ..
                }
            )
        {
            return None;
        }
    }
    let index = find_spatial_index_for_column(table, column, hints)?;
    if !geographic {
        planar_srid(table, column)?;
    }
    if index.predicate.is_some() {
        return None;
    }
    let fraction = if expr_has_placeholder(center) || expr_has_placeholder(limit) {
        // The execution-time key may differ from the planning-time peek.
        0.01
    } else {
        let bounds = crate::engine::expr::with_suppressed_expression_warnings(|| {
            if geographic {
                geographic_window(table, index, center, limit).map(|q| q.bounds)
            } else {
                bind_radius(
                    table,
                    index,
                    center,
                    limit,
                    metric == SpatialMetric::Maximum,
                )
                .map(|v| v.2)
            }
        })?;
        // A seam-crossing query covers two intervals in stored longitude.
        // Sample a bounded number of trees and weight by partition size.
        let leaves = if table.is_partitioned() {
            table.storage_ids()
        } else {
            vec![table.id]
        };
        let count = leaves.len().min(4);
        let mut total = 0.;
        let mut weight = 0.;
        for i in 0..count {
            let id = leaves[i * leaves.len() / count];
            let rows = table
                .stats
                .partition_stats
                .get(&id)
                .map_or(1., |s| s.row_count.max(1) as f64);
            let sample = |b| {
                db.spatial_estimate_fraction(id, &index.name, b)
                    .unwrap_or(0.1)
            };
            let mut fraction = sample(bounds);
            if geographic && (bounds.miny < -180. || bounds.maxy > 180.) {
                let shift = if bounds.miny < -180. { 360. } else { -360. };
                fraction += sample(Mbr::new(
                    bounds.minx,
                    bounds.miny + shift,
                    bounds.maxx,
                    bounds.maxy + shift,
                ));
            }
            total += rows * fraction.min(1.);
            weight += rows;
        }
        if weight > 0. {
            total / weight
        } else {
            0.1
        }
    };
    Some((
        index,
        SpatialProbe::Radius {
            metric,
            center: center.clone(),
            radius: Box::new(limit.clone()),
            inclusive,
        },
        fraction,
    ))
}

// Prefer an ordered alternative for a lone indexed range unless forced.
fn references_column(e: &Expr, column: &str) -> bool {
    if let Expr::Binary { left, right, .. } = e {
        references_column(left, column) || references_column(right, column)
    } else {
        expr_column_name(e).is_some_and(|n| n.eq_ignore_ascii_case(column))
    }
}
fn has_equality(e: &Expr) -> bool {
    match e {
        Expr::Binary {
            op: BinaryOp::Eq, ..
        } => true,
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => has_equality(left) || has_equality(right),
        _ => false,
    }
}
// These one-argument readers are total on the indexed column's declared
// domain. Keep their ordinary projection after ranking. An option, setter,
// computed argument or less specific type can introduce diagnostics which
// must not be hidden by discarding rows before SQL evaluation.
fn nearest_reader(expr: &Expr, column: &str, table: &TableSchema) -> bool {
    let Expr::Function {
        name,
        args,
        distinct: false,
    } = expr
    else {
        return false;
    };
    let [arg] = args.as_slice() else {
        return false;
    };
    if !expr_column_name(arg).is_some_and(|n| n.eq_ignore_ascii_case(column)) {
        return false;
    }
    let Some(spec) = crate::engine::geo::sql::function_spec(&name.to_ascii_uppercase()) else {
        return false;
    };
    match spec.canonical_id {
        "ST_ASTEXT" | "ST_ASBINARY" | "ST_ASEWKT" | "ST_ASEWKB" | "ST_ASHEXEWKB"
        | "ST_GEOMETRYTYPE" | "ST_SRID" | "ST_DIMENSION" | "ST_ISEMPTY" | "ST_NPOINTS"
        | "ST_NDIMS" | "ST_ISCOLLECTION" => true,
        "ST_X" | "ST_Y" | "ST_LONGITUDE" | "ST_LATITUDE" => {
            let Ok(pos) = table.column_index(column) else {
                return false;
            };
            let DataTypeKind::Geometry {
                subtype: crate::storage::schema::GeometrySubtype::Point,
                srid: Some(srid),
            } = table.columns[pos].data_type
            else {
                return false;
            };
            matches!(spec.canonical_id, "ST_X" | "ST_Y") || srid == 4326
        }
        _ => false,
    }
}

// The executor may take a bounded prefix from each overlapping point
// partition, then reopen competitive walks. Avoid paying for another
// descent when the expected local work is less than half a batch.
pub(crate) fn partition_prefix_len(
    k: usize,
    total: f64,
    matches: f64,
    partitions: usize,
) -> Option<usize> {
    if !(3..=32).contains(&partitions) {
        return None;
    }
    let expected = k as f64 * total / (partitions as f64 * matches.max(1.));
    let prefix = (expected * 1.125).ceil() as usize;
    (32..=2048)
        .contains(&prefix)
        .then(|| prefix.next_multiple_of(8))
}

// In overlapping partitions the i-th local walk contributes roughly K/i
// winners under uniform interleaving. The first walk establishes the
// cutoff and subsequent walks progressively tighten it. Count only roots
// covering this point, without extrapolating beyond the bounded sample.
// This is a cost hint only. Missing estimates never exclude a partition.
fn overlapping_walks_favor_scan(
    db: &Database,
    table: &TableSchema,
    index: &IndexSchema,
    center: &Expr,
    ids: &[u64],
    probes: f64,
    matches: f64,
    can_batch: bool,
) -> bool {
    // For a complete order, budget two passes over the expected probes
    // instead of a full harmonic series. Poor locality keeps the old walk.
    // If even the series cannot cross the threshold, skip sampling too.
    if can_batch && 2. * probes < matches {
        return false;
    }
    let sample = ids.len().min(8);
    let mut cost = probes;
    let Some(needed) = (2..=sample).find(|&n| {
        cost += probes / n as f64;
        cost >= matches
    }) else {
        return false;
    };
    if expr_has_placeholder(center) {
        return false;
    }
    let Some(Geom::Point(p)) = crate::engine::expr::with_suppressed_expression_warnings(|| {
        probe(table, index, center, false)
    }) else {
        return false;
    };
    let query = Mbr::of_coord(p).into();
    let mut overlap = 0;
    for i in 0..sample {
        let id = ids[i * ids.len() / sample];
        match db.spatial_knn_root_sample(id, &index.name, query, false) {
            Ok((0., _)) => overlap += 1,
            Ok(_) => {}
            Err(_) => return false,
        }
        if overlap >= needed {
            return true;
        }
        if overlap + (sample - i - 1) < needed {
            return false;
        }
    }
    false
}

pub(super) fn nearest(
    db: &Database,
    table: &PlanTable,
    select: &Select,
    hints: &ScanHints<'_>,
    filter: Option<&Expr>,
) -> Option<PhysicalPlan> {
    use crate::engine::cbo::{operator_cost, CboContext};
    let k = hints.limit_with_offset?;
    let order = select.order_by.first()?;
    if !order.asc
        || k == 0
        || k > topk_max_heap_from_env()
        || select.distinct
        || select.sql_calc_found_rows
        || select.for_update
        || select.lock_clause.is_some()
        || table.sample.is_some()
        || table.system_time.is_some()
        || select.selection.is_some() != filter.is_some()
        || filter.is_some_and(|f| {
            !safe_inner_filter(&table.schema, f)
                || (!has_equality(f)
                    && !hints
                        .index_hints
                        .iter()
                        .any(|hint| matches!(hint.hint_type, IndexHintType::Force))
                    && !table.schema.is_partitioned()
                    && table.schema.indexes.iter().any(|i| {
                        i.index_type.eq_ignore_ascii_case("BTREE")
                            && i.columns.first().is_some_and(|n| references_column(f, n))
                    }))
        })
        || !select.joins.is_empty()
        || select.from.len() != 1
        || !hints.fulltext_matches.is_empty()
        || table.schema.row_security.enabled
        || select.order_by[1..].iter().any(|o| {
            expr_column_name(resolve_order_alias(&o.expr, &select.projection))
                .is_none_or(|name| table.schema.column_index(name).is_err())
        })
    {
        return None;
    }
    let (column, center, order_metric) =
        arguments(resolve_order_alias(&order.expr, &select.projection))?;
    let geographic = order_metric.geographic().is_some();
    if geographic {
        let col = &table.schema.columns[table.schema.column_index(column).ok()?];
        if col.nullable
            || !matches!(
                col.data_type,
                DataTypeKind::Geometry {
                    srid: Some(4326),
                    ..
                }
            )
        {
            return None;
        }
    } else {
        planar_srid(&table.schema, column)?;
    }
    let index = find_spatial_index_for_column(&table.schema, column, hints)?;
    if index.predicate.is_some()
        || !index_allowed_by_hints(&index.name, hints.index_hints, IndexHintScope::OrderBy)
    {
        return None;
    }
    // Do not discard rows before evaluating side effects or diagnostics in
    // computed projection expressions. The distance itself may be projected.
    let key = resolve_order_alias(&order.expr, &select.projection);
    for item in &select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            continue;
        };
        if expr_column_name(expr).is_some()
            || scalar(expr)
            || expr_semantically_eq(expr, key)
            || nearest_reader(expr, column, &table.schema)
        {
            continue;
        }
        // Projection folding can replace POINT(...) by a geometry value
        // after the ORDER BY alias has already been expanded. A validated,
        // immutable probe on the same column is also safe to project.
        // Never treat a planning-time placeholder peek as a fixed point.
        let (projected, probe, metric) = arguments(expr)?;
        if metric != order_metric
            || !projected.eq_ignore_ascii_case(column)
            || !matches!(probe, Expr::BoundValue(Value::Geometry(_)))
            || self::probe(&table.schema, index, probe, geographic).is_none()
        {
            return None;
        }
    }
    // A scalar integer secondary key has an exact total order. Other
    // expressions, NULL placements and collations keep all distance ties.
    let tie_key = select.order_by.get(1).and_then(|order| {
        let name = expr_column_name(resolve_order_alias(&order.expr, &select.projection))?;
        let pos = table.schema.column_index(name).ok()?;
        let col = &table.schema.columns[pos];
        (col.data_type.is_integer()
            && !col.nullable
            && !col.unsigned
            && col.generated_expr.is_none())
        .then_some((pos, order.asc))
    });
    let total = table.schema.stats.row_count as f64;
    // Account for both the discovery pass and exact reranking. Avoid
    // exchanging a short sequential scan for repeated tree descents.
    let partitions = table
        .schema
        .is_partitioned()
        .then(|| table.schema.storage_ids());
    let fanout = partitions.as_ref().map_or(1, |ids| ids.len().max(1));
    let probe_factor = 8.;
    let candidates = (k as f64 * probe_factor).max(32.) * fanout as f64;
    if candidates >= total {
        return None;
    }
    // The spatial tree does not contain the residual key. For a measured
    // equality with selectivity s, even a globally ordered stream needs
    // about K/s heap probes. A scan filters in batches and only scores
    // matching rows. Apply the existing scan crossover to those probes
    // without multiplying by fanout again or extrapolating a default s.
    if let Some(
        f @ Expr::Binary {
            op: BinaryOp::Eq, ..
        },
    ) = filter
    {
        if !geographic
            && !hints
                .index_hints
                .iter()
                .any(|h| matches!(h.hint_type, IndexHintType::Force))
            && matches!(
                table.schema.columns[table.schema.column_index(column).ok()?].data_type,
                DataTypeKind::Geometry {
                    subtype: crate::storage::schema::GeometrySubtype::Point,
                    ..
                }
            )
            && !matches!(
                filter_rows_source(&table.schema, f),
                crate::engine::cbo::SelectivitySource::Default
            )
        {
            let matches = estimate_filter_rows(&table.schema, f, total);
            let probes = k as f64 * probe_factor;
            if probes >= matches
                || partitions.as_ref().is_some_and(|ids| {
                    overlapping_walks_favor_scan(
                        db,
                        &table.schema,
                        index,
                        center,
                        ids,
                        probes,
                        matches,
                        select.order_by.len() == 1 + usize::from(tie_key.is_some())
                            && partition_prefix_len(k, total, matches, ids.len()).is_some(),
                    )
                })
            {
                return None;
            }
        }
    }
    let width = operator_cost::estimated_row_width(&table.schema);
    let pages = operator_cost::estimated_heap_pages(total, width);
    let cost = operator_cost::index_lookup(&CboContext::from_db(db), 2., candidates, pages, width);
    Some(PhysicalPlan::SpatialScan {
        table: table.clone(),
        index: index.clone(),
        filter: filter.cloned(),
        query_probe: SpatialProbe::Nearest {
            metric: order_metric,
            tie_key,
            center: center.clone(),
            k,
            offset: limit_usize(select.offset.as_ref()).unwrap_or(0),
            binding: limit_binding_of(select),
        },
        estimated_rows: candidates,
        access_rows: candidates,
        cost,
        possible_keys: vec![index.name.clone()],
        hint_note: None,
        projected_columns: None,
    })
}
