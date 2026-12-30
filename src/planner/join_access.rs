//! Candidate access for joins that must retain physical row identities.
//! Plans live for one statement execution. They narrow base inputs only,
//! never consume a residual or decide which rows to lock or write.
use super::{write_in_lookup_preserves_comparison, PlanConstraintValue};
use crate::engine::executor::mem_budget::ScopedCharge;
use crate::parser::{BinaryOp, Expr, Join, JoinType, TableRef};
use crate::storage::{
    ColumnSchema, DataTypeKind, IndexBound, IndexKey, KeyPart, ParamTarget, TableSchema,
};
use crate::types::{QueryError, Value};

pub(crate) struct Source<'a> {
    pub alias: &'a str,
    pub reference: Option<&'a TableRef>,
    pub hints: &'a [crate::parser::QueryHint],
    pub table: &'a TableSchema,
}

pub(crate) struct Plan {
    pub inputs: Vec<Option<Lookup>>,
    _memory: ScopedCharge,
}

pub(crate) struct Lookup {
    pub index: String,
    pub unique: bool,
    pub bounds: Bounds,
}

pub(crate) enum Bounds {
    Keys(Vec<IndexKey>),
    FromRow(Dependent),
    Range(IndexBound, IndexBound),
}

pub(crate) struct Dependent {
    pub source: usize,
    pub template: IndexKey,
    pub parts: Vec<(usize, usize, ParamTarget)>,
}

impl Lookup {
    pub fn access_type(&self) -> &'static str {
        match &self.bounds {
            Bounds::Range(..) => "range",
            Bounds::Keys(keys) if keys.len() > 1 => "range",
            Bounds::FromRow(_) if self.unique => "eq_ref",
            _ if self.unique => "const",
            _ => "ref",
        }
    }
}

/// Expression safety only. Callers must separately prove which inputs a
/// predicate can restrict, especially across null-extending joins.
fn safe_predicates(joins: &[Join], selection: Option<&Expr>) -> bool {
    fn simple(expr: &Expr) -> bool {
        use crate::parser::BinaryOp;
        match expr {
            Expr::Binary {
                left,
                op:
                    BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Eq
                    | BinaryOp::NotEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq
                    | BinaryOp::Lt
                    | BinaryOp::LtEq,
                right,
            } => simple(left) && simple(right),
            Expr::IsNull(inner) | Expr::IsNotNull(inner) => simple(inner),
            Expr::Function {
                name,
                args,
                distinct: false,
            } => {
                // Constant folding can wrap a literal CONCAT path with
                // its result domain. Only accept a validated constant
                // here, never strip the domain to derive an index key.
                if name.eq_ignore_ascii_case("__TYPED_CONST") {
                    return matches!(
                        crate::engine::expr_type::typed_constant_payload(args),
                        Ok(Expr::Literal(_) | Expr::BoundValue(_))
                    );
                }
                // These builtins are local and have no side effects. The
                // clock is statement-stable and never a lookup key here.
                [
                    "IFNULL",
                    "COALESCE",
                    "CAST",
                    // A computed residual (e.g. a JSON path) does not
                    // invalidate independent mandatory key equalities.
                    // Recurse into every argument before allowing probes.
                    "CONCAT",
                    "JSON_UNQUOTE",
                    "JSON_EXTRACT",
                    "NOW",
                    "CURRENT_TIMESTAMP",
                    "__ENUM_CMP",
                    "__SET_CMP",
                    "__SET_CMP_BINARY",
                ]
                .iter()
                .any(|builtin| name.eq_ignore_ascii_case(builtin))
                    && args.iter().all(simple)
            }
            Expr::InList { expr, list, .. } => simple(expr) && list.iter().all(simple),
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Literal(_)
            | Expr::BoundValue(_)
            | Expr::Placeholder(_) => true,
            _ => false,
        }
    }
    selection.is_none_or(simple)
        && joins
            .iter()
            .all(|j| j.derived.is_none() && j.condition.as_ref().is_none_or(simple))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Field {
    input: usize,
    column: usize,
}

fn field(tables: &[Source<'_>], expr: &Expr) -> Option<Field> {
    let Expr::CompoundIdentifier(path) = expr else {
        return None;
    };
    let [alias, name] = path.as_slice() else {
        return None;
    };
    let input = tables
        .iter()
        .position(|t| t.alias.eq_ignore_ascii_case(alias))?;
    let column = tables[input].table.find_column_index(name)?;
    Some(Field { input, column })
}

fn domain(column: &ColumnSchema) -> Option<ParamTarget> {
    if !column.data_type.is_integer()
        && !matches!(
            column.data_type,
            DataTypeKind::VarChar { .. }
                | DataTypeKind::Char { .. }
                | DataTypeKind::VarBinary { .. }
                | DataTypeKind::Date
                | DataTypeKind::DateTime { .. }
                | DataTypeKind::Time { .. }
        )
    {
        return None;
    }
    Some(super::index_bounds::join_column_target(column))
}

fn compatible(tables: &[Source<'_>], a: Field, b: Field) -> bool {
    let target = |f: Field| domain(&tables[f.input].table.columns[f.column]);
    match (target(a), target(b)) {
        (
            Some(ParamTarget::Int | ParamTarget::UInt),
            Some(ParamTarget::Int | ParamTarget::UInt),
        ) => true,
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

// Never narrow a numeric comparison to a string spelling or convert
// through f64. Text keys use the very same collation as the stored index.
fn key_part(value: &Value, target: ParamTarget) -> Option<KeyPart> {
    use ParamTarget::*;
    match (target, value) {
        (Int, Value::Int(v)) => Some(KeyPart::Int(*v)),
        (Int, Value::UInt(v)) => Some(KeyPart::Int((*v).try_into().ok()?)),
        (UInt, Value::Int(v)) => Some(KeyPart::UInt((*v).try_into().ok()?)),
        (UInt, Value::UInt(v)) => Some(KeyPart::UInt(*v)),
        (
            String | CharString | CollatedString { .. } | CollatedCharString { .. },
            Value::String(_) | Value::SmallString(_),
        )
        | (Bytes, Value::Bytes(_)) => KeyPart::for_target(value.clone(), target).ok(),
        (Date, Value::Date(_)) | (DateTime, Value::DateTime(_)) | (Time, Value::Time(_)) => {
            KeyPart::for_target(value.clone(), target).ok()
        }
        _ => None,
    }
}

// NULL and out-of-domain integers cannot satisfy ordinary equality.
// Keep this separate from range bounds, where an out-of-domain endpoint
// can admit the entire index. None still means an unsafe conversion.
pub(crate) fn equality_part(value: &Value, target: ParamTarget) -> Option<KeyPart> {
    match (target, value) {
        (_, Value::Null) => Some(KeyPart::Null),
        (ParamTarget::UInt, Value::Int(n)) if *n < 0 => Some(KeyPart::Null),
        (ParamTarget::Int, Value::UInt(n)) if *n > i64::MAX as u64 => Some(KeyPart::Null),
        _ => key_part(value, target),
    }
}

// A column of an already typed tableless UNION ALL. The ordinal is
// resolved once. Keep the correlation between columns of the same row.
pub(crate) struct Literals<'a> {
    pub alias: &'a str,
    pub rows: &'a crate::engine::api::CteResult,
}

impl Literals<'_> {
    fn column(&self, expr: &Expr) -> Option<usize> {
        let Expr::CompoundIdentifier(path) = expr else {
            return None;
        };
        let [alias, name] = path.as_slice() else {
            return None;
        };
        if !alias.eq_ignore_ascii_case(self.alias) {
            return None;
        }
        let mut matches = self
            .rows
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name.eq_ignore_ascii_case(name));
        let (pos, _) = matches.next()?;
        matches.next().is_none().then_some(pos)
    }
}

#[derive(Clone, Copy)]
enum Bound<'a> {
    Values(&'a [Expr]),
    Literal(usize),
}

struct Constraints<'a> {
    bounds: Vec<(Field, Bound<'a>)>,
    links: Vec<(Field, Field)>,
    ranges: Vec<(Field, BinaryOp, &'a Expr)>,
}

impl<'a> Constraints<'a> {
    fn collect(
        tables: &[Source<'_>],
        joins: &'a [Join],
        selection: Option<&'a Expr>,
        literals: Option<&Literals<'_>>,
    ) -> Self {
        let inner = joins
            .iter()
            .all(|j| matches!(j.join_type, JoinType::Inner | JoinType::Cross));
        let resolve = |expr: &Expr| {
            if let Expr::Identifier(name) = expr {
                if literals.is_some() {
                    return None;
                }
                let mut fields = tables.iter().enumerate().filter_map(|(input, t)| {
                    Some(Field {
                        input,
                        column: t.table.find_column_index(name)?,
                    })
                });
                let f = fields.next()?;
                return fields.next().is_none().then_some(f);
            }
            field(tables, expr)
        };
        let mut bounds = Vec::new();
        let mut links = Vec::new();
        let mut ranges = Vec::new();
        let mut right_only = Vec::new();
        let terms = selection.into_iter().map(|e| (0, e)).chain(
            joins
                .iter()
                .enumerate()
                .filter_map(|(i, j)| Some((i + 1, j.condition.as_ref()?))),
        );
        for (step, expr) in terms {
            // An outer ON cannot filter its preserved input. Likewise an
            // outer WHERE equality does not define which rows can match.
            let mandatory = step == 0 || inner;
            for term in crate::planner::expr_conjuncts(expr) {
                match term {
                    Expr::Binary {
                        left,
                        op: BinaryOp::Eq,
                        right,
                    } => {
                        for (a, b) in [(left, right), (right, left)] {
                            let Some(f) = resolve(a) else { continue };
                            if let Some(g) = resolve(b) {
                                if f.input > g.input
                                    && (step == f.input || inner)
                                    && compatible(tables, f, g)
                                {
                                    links.push((g, f));
                                }
                            } else if matches!(
                                b.as_ref(),
                                Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_)
                            ) {
                                let bound = (f, Bound::Values(std::slice::from_ref(b.as_ref())));
                                if mandatory {
                                    bounds.push(bound);
                                } else if tables.len() == 2
                                    && f.input == 1
                                    && joins[0].join_type == JoinType::Left
                                {
                                    right_only.push(bound);
                                }
                            } else if inner {
                                if let Some(i) = literals.and_then(|l| l.column(b)) {
                                    bounds.push((f, Bound::Literal(i)));
                                }
                            }
                        }
                    }
                    Expr::InList {
                        expr,
                        list,
                        negated: false,
                    } if mandatory => {
                        if let Some(f) = resolve(expr) {
                            bounds.push((f, Bound::Values(list.as_slice())));
                        }
                    }
                    Expr::Binary {
                        left,
                        op: op @ (BinaryOp::Gt | BinaryOp::GtEq | BinaryOp::Lt | BinaryOp::LtEq),
                        right,
                    } if mandatory => {
                        if let Some(f) = resolve(left) {
                            ranges.push((f, *op, right.as_ref()));
                        }
                    }
                    _ => (),
                }
            }
        }
        // Inner equalities are transitive. For outer joins only propagate
        // WHERE restrictions on matching components. Never feed a derived
        // restriction back into the preserved side via another ON term.
        let direct = bounds.len();
        if inner {
            for _ in 0..links.len() {
                let before = bounds.len();
                for &(a, b) in &links {
                    for (from, to) in [(a, b), (b, a)] {
                        if !bounds.iter().any(|(f, _)| *f == to) {
                            if let Some(&(_, values)) = bounds.iter().find(|(f, _)| *f == from) {
                                bounds.push((to, values));
                            }
                        }
                    }
                }
                if bounds.len() == before {
                    break;
                }
            }
        } else {
            for &(first, _) in &links {
                if first.input != 0 {
                    continue;
                }
                let mut group = vec![first];
                for next in 1..tables.len() {
                    let Some(&(_, f)) = links
                        .iter()
                        .find(|(prior, f)| f.input == next && group.contains(prior))
                    else {
                        break;
                    };
                    group.push(f);
                }
                if group.len() != tables.len() {
                    continue;
                }
                if let Some(&(_, values)) = bounds[..direct].iter().find(|(f, _)| group.contains(f))
                {
                    for f in group {
                        if !bounds.iter().any(|(other, _)| *other == f) {
                            bounds.push((f, values))
                        }
                    }
                }
            }
        }
        // A LEFT JOIN ON constant can restrict the right lookup, but
        // propagating it to the left would remove unmatched rows.
        bounds.extend(right_only);
        Self {
            bounds,
            links,
            ranges,
        }
    }
}

fn constant(expr: &Expr, target: ParamTarget) -> Option<KeyPart> {
    if !matches!(
        expr,
        Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_)
    ) {
        return None;
    }
    let constraint = super::join_constraint(expr, target)?;
    let value = match constraint {
        PlanConstraintValue::Concrete(value) => value,
        PlanConstraintValue::Param(i) => crate::engine::params::current_param(i)?,
        PlanConstraintValue::Statement(_) => return None,
    };
    if matches!(value, Value::Null) {
        return Some(KeyPart::Null);
    }
    if matches!(
        target,
        ParamTarget::Date | ParamTarget::DateTime | ParamTarget::Time
    ) {
        let c = PlanConstraintValue::Concrete(value);
        if !write_in_lookup_preserves_comparison(target, std::slice::from_ref(&c)) {
            return None;
        }
        return c.try_into_key_part(target);
    }
    equality_part(&value, target)
}

type Part = (Field, ParamTarget);

// One varying domain per lookup. Never take a Cartesian product of IN lists.
fn static_keys(
    parts: &[(ParamTarget, Bound<'_>)],
    literals: Option<&Literals<'_>>,
    charge: &mut ScopedCharge,
) -> Result<Option<Bounds>, QueryError> {
    let mut count = 1;
    let mut literal_rows = None;
    for (_, bound) in parts {
        match bound {
            Bound::Values(values) if values.len() != 1 => {
                if count != 1 || literal_rows.is_some() {
                    return Ok(None);
                }
                count = values.len();
            }
            Bound::Literal(_) if literal_rows.is_none() => {
                if count != 1 {
                    return Ok(None);
                }
                let Some(lit) = literals else { return Ok(None) };
                count = lit.rows.store.nrows();
                literal_rows = Some(lit.rows);
            }
            _ => {}
        }
    }
    let mut keys = Vec::new();
    'tuple: for i in 0..count {
        crate::engine::cancel::check_cancelled()?;
        let row = if let Some(result) = literal_rows {
            result.store.copy_row(i)?
        } else {
            None
        };
        let mut key = IndexKey(Default::default());
        for &(target, bound) in parts {
            let part = match bound {
                Bound::Values(values) => {
                    constant(&values[if values.len() == 1 { 0 } else { i }], target)
                }
                Bound::Literal(pos) => match row.as_ref().and_then(|r| r.get(pos)) {
                    Some(Value::Null) => continue 'tuple,
                    // Do not assume the set result has the index's collation.
                    Some(v @ (Value::Int(_) | Value::UInt(_))) => equality_part(v, target),
                    _ => None,
                },
            };
            let Some(part) = part else { return Ok(None) };
            if matches!(part, KeyPart::Null) {
                continue 'tuple;
            }
            key.0.push(part);
        }
        let bytes = key.heap_capacity_bytes();
        charge.push_owned(&mut keys, key, bytes)?;
    }
    keys.sort_unstable();
    keys.dedup();
    Ok(Some(Bounds::Keys(keys)))
}

impl Constraints<'_> {
    fn dependent(&self, columns: &[Part], prior: &[Option<Lookup>]) -> Option<Bounds> {
        let mut source = None;
        let mut template = IndexKey(Default::default());
        let mut parts = Vec::new();
        for (pos, &(f, target)) in columns.iter().enumerate() {
            if let Some((driver, _)) = self.links.iter().find(|(a, b)| {
                *b == f && prior[a.input].is_some() && source.is_none_or(|s| s == a.input)
            }) {
                source = Some(driver.input);
                parts.push((pos, driver.column, target));
                template.0.push(KeyPart::Null);
            } else {
                let (_, Bound::Values([expr])) = self.bounds.iter().find(|(c, _)| *c == f)? else {
                    return None;
                };
                let value = constant(expr, target)?;
                if value == KeyPart::Null {
                    return None;
                }
                template.0.push(value);
            }
        }
        Some(Bounds::FromRow(Dependent {
            source: source?,
            template,
            parts,
        }))
    }

    // Use a two-sided interval only when storage order matches both
    // comparisons. In particular, never round a numeric range endpoint.
    fn interval(&self, (field, target): Part) -> Option<Bounds> {
        if !matches!(
            target,
            ParamTarget::Int
                | ParamTarget::UInt
                | ParamTarget::Date
                | ParamTarget::Time
                | ParamTarget::DateTime
        ) {
            return None;
        }
        let (mut low, mut high) = (None, None);
        for &(_, op, value) in self.ranges.iter().filter(|(f, _, _)| *f == field) {
            let v = super::expr_literal_value(value).or_else(|| match value {
                Expr::Placeholder(i) => crate::engine::params::current_param(*i),
                _ => None,
            })?;
            let key = IndexKey::from(vec![key_part(&v, target)?]);
            let bound = IndexBound {
                key,
                inclusive: matches!(op, BinaryOp::GtEq | BinaryOp::LtEq),
            };
            if matches!(op, BinaryOp::Gt | BinaryOp::GtEq) {
                low = Some(bound)
            } else {
                high = Some(bound)
            }
        }
        let (low, high) = (low?, high?);
        (low.key <= high.key).then_some(Bounds::Range(low, high))
    }

    fn choose(
        &self,
        source: &Source<'_>,
        prior: &[Option<Lookup>],
        literals: Option<&Literals<'_>>,
        allow_dependency: bool,
        memory: &mut ScopedCharge,
    ) -> Result<Option<Lookup>, QueryError> {
        let table = source.table;
        if table.is_partitioned()
            || table.system
            || table.id == 0
            || table.row_security.enabled
            || source.reference.is_some_and(|r| r.sample.is_some())
        {
            return Ok(None);
        }
        if super::query_hint_full_scan(source.hints, source.alias, &table.name) {
            return Ok(None);
        }
        let hints = super::ScanHints {
            index_hints: source.reference.map_or(&[], |r| r.index_hints.as_slice()),
            query_hints: source.hints,
            table_name: source.alias,
            ..super::ScanHints::none()
        };
        let allowed = super::ScanIndexHints::new(&hints, &table.name);
        let mut best = None;
        let mut best_rank = None;
        let mut retained = memory.sibling();
        for index in table.iter_queryable_indexes().filter(|i| {
            i.supports_scalar_access()
                && !i.expanded_unique()
                && !i.columns.is_empty()
                && i.key_parts_are_exact(i.columns.len())
                && i.predicate.is_none()
                && !i.has_expression_parts()
                && i.included_columns.is_empty()
                && allowed.allows(&i.name, hints.index_hints, super::IndexHintScope::Join)
        }) {
            let columns = index
                .columns
                .iter()
                .map_while(|name| {
                    let column = table.find_column_index(name)?;
                    Some((
                        Field {
                            input: prior.len(),
                            column,
                        },
                        domain(&table.columns[column])?,
                    ))
                })
                .collect::<Vec<_>>();
            // Prefer full unique keys, then the longest bound prefix.
            for width in (1..=columns.len()).rev() {
                let unique = index.enforces_uniqueness() && width == index.columns.len();
                let prefix = &columns[..width];
                let mut charge = memory.sibling();
                let parts = prefix
                    .iter()
                    .map(|(field, target)| {
                        let (_, values) = self.bounds.iter().find(|(f, _)| f == field)?;
                        Some((*target, *values))
                    })
                    .collect::<Option<Vec<_>>>();
                let mut bounds = if let Some(parts) = parts {
                    static_keys(&parts, literals, &mut charge)?
                } else {
                    None
                };
                if bounds.is_none() && allow_dependency {
                    bounds = self.dependent(prefix, prior);
                }
                if bounds.is_none() && index.columns.len() == 1 {
                    bounds = self.interval(columns[0]);
                }
                let Some(bounds) = bounds else { continue };
                let equality = !matches!(bounds, Bounds::Range(..));
                // One static unique key is an absolute upper bound of
                // one physical row. Do not replace it with a wider IN list.
                let single = matches!(&bounds, Bounds::Keys(keys) if keys.len()<=1);
                if unique && single {
                    memory.absorb(&mut charge);
                    return Ok(Some(Lookup {
                        index: index.name.clone(),
                        unique,
                        bounds,
                    }));
                }
                let rank = (unique && equality, equality, width, single);
                if best_rank.is_none_or(|current| rank > current) {
                    if let Bounds::FromRow(d) = &bounds {
                        charge.add_non_spillable(d.template.heap_capacity_bytes())?
                    }
                    best_rank = Some(rank);
                    best = Some(Lookup {
                        index: index.name.clone(),
                        unique,
                        bounds,
                    });
                    retained = charge;
                }
                break;
            }
        }
        memory.absorb(&mut retained);
        Ok(best)
    }
}

impl Plan {
    pub fn build(
        tables: &[Source<'_>],
        joins: &[Join],
        selection: Option<&Expr>,
        literals: Option<&Literals<'_>>,
    ) -> Result<Self, QueryError> {
        let mut memory = ScopedCharge::new(0);
        let mut inputs = Vec::with_capacity(tables.len());
        if !tables
            .iter()
            .any(|t| t.reference.is_some_and(|r| !r.column_aliases.is_empty()))
            && safe_predicates(joins, selection)
            && joins
                .iter()
                .all(|j| !matches!(j.join_type, JoinType::Semi | JoinType::Anti))
            && (literals.is_none() || joins.iter().all(|j| j.join_type == JoinType::Inner))
        {
            let constraints = Constraints::collect(tables, joins, selection, literals);
            for table in tables {
                let dependent = literals.is_none()
                    && !inputs.is_empty()
                    && matches!(
                        joins[inputs.len() - 1].join_type,
                        JoinType::Left | JoinType::Inner | JoinType::Cross
                    );
                inputs.push(constraints.choose(
                    table,
                    &inputs,
                    literals,
                    dependent,
                    &mut memory,
                )?);
            }
        }
        Ok(Self {
            inputs,
            _memory: memory,
        })
    }
}
