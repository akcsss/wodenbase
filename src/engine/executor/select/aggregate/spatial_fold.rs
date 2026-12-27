//! Streaming spatial reductions. Only an explicit ORDER BY retains source rows.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;
use crate::engine::executor::memory_footprint::AllocatedBytes;
use crate::engine::geo::sql::fold;

#[derive(Clone)]
enum State {
    Line(fold::LineBuilder),
    Union(Option<Geom>),
}
impl State {
    fn union(&self) -> bool {
        matches!(self, Self::Union(_))
    }
    fn bytes(&self) -> usize {
        match self {
            Self::Line(line) => line.heap_bytes(),
            Self::Union(g) => g.as_ref().map_or(0, geometry_payload_bytes),
        }
    }
    fn push(&mut self, g: Geom) -> Result<(), QueryError> {
        match self {
            Self::Line(line) => line.add(&g),
            Self::Union(current) => {
                *current = Some(match current.take() {
                    Some(prev) => fold::union_step(prev, g)?,
                    None => g,
                });
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
struct Entry {
    geom: Geom,
    keys: Vec<Value>,
}

#[derive(Clone)]
pub(super) struct SpatialFold {
    state: State,
    srid: Option<u32>,
    fields: Vec<SortField>,
    entries: Vec<Entry>,
    payload: usize,
    merge_error: Option<QueryError>,
}

impl SpatialFold {
    pub(super) fn new(union: bool, fields: Vec<SortField>) -> Self {
        Self {
            state: if union {
                State::Union(None)
            } else {
                State::Line(Default::default())
            },
            srid: None,
            fields,
            entries: Vec::new(),
            payload: 0,
            merge_error: None,
        }
    }
    fn accept_srid(&mut self, srid: u32) -> Result<(), QueryError> {
        if let Some(prev) = self.srid {
            if srid != prev {
                return Err(srid_mismatch(
                    if self.state.union() {
                        "ST_MemUnion"
                    } else {
                        "ST_MakeLine"
                    },
                    prev,
                    srid,
                ));
            }
        }
        self.srid = Some(srid);
        Ok(())
    }
    fn add(&mut self, value: &Value, keys: Vec<Value>) -> Result<(), QueryError> {
        if matches!(value, Value::Null) {
            return Ok(());
        }
        let Some(g) = fold::input(value, self.state.union())? else {
            return Ok(());
        };
        self.accept_srid(g.srid)?;
        if self.fields.is_empty() {
            return self.state.push(g.geom);
        }
        if keys.len() != self.fields.len() {
            return Err(invalid_gis_data("spatial aggregate ORDER BY"));
        }
        self.payload += geometry_payload_bytes(&g.geom)
            + keys.capacity() * std::mem::size_of::<Value>()
            + keys
                .iter()
                .map(AllocatedBytes::allocated_bytes)
                .sum::<usize>();
        self.entries.push(Entry { geom: g.geom, keys });
        Ok(())
    }
    fn combine(&mut self, other: Self) -> Result<(), QueryError> {
        if let Some(e) = other.merge_error {
            return Err(e);
        }
        let Some(srid) = other.srid else {
            return Ok(());
        };
        self.accept_srid(srid)?;
        check_cancelled()?;
        if !self.fields.is_empty() {
            // Sort once across all partitions. Local ordering alone loses
            // interleaved rows with equal group keys.
            self.payload += other.payload;
            self.entries.extend(other.entries);
            return Ok(());
        }
        match (&mut self.state, other.state) {
            (State::Line(a), State::Line(b)) => a.merge(b),
            (s @ State::Union(_), State::Union(Some(g))) => s.push(g),
            _ => unreachable!("mismatched spatial aggregate states"),
        }
    }
}

impl Accumulator for SpatialFold {
    fn update(&mut self, value: Value) -> Result<(), QueryError> {
        self.update_ref(&value)
    }
    fn update_ref(&mut self, value: &Value) -> Result<(), QueryError> {
        self.add(value, Vec::new())
    }
    fn update_ordered(&mut self, value: Value, keys: Vec<Value>) -> Result<(), QueryError> {
        self.add(&value, keys)
    }
    fn finalize(mut self: Box<Self>) -> Result<Value, QueryError> {
        if let Some(e) = self.merge_error {
            return Err(e);
        }
        let Some(srid) = self.srid else {
            return Ok(Value::Null);
        };
        check_cancelled()?;
        let mut scratch = ScopedCharge::new(0);
        if !self.entries.is_empty() {
            // Account for stable sort scratch and the growing result while
            // the executor still owns the original per-group state charge.
            scratch.add_non_spillable(std::mem::size_of_val(self.entries.as_slice()))?;
            let fields = &self.fields;
            self.entries.sort_by(|a, b| {
                for (i, f) in fields.iter().enumerate() {
                    let ord = compare_value_for_sort(&a.keys[i], &b.keys[i], *f);
                    if !ord.is_eq() {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            let mut peak = 0;
            for row in self.entries {
                check_cancelled()?;
                self.state.push(row.geom)?;
                let bytes = self.state.bytes();
                if bytes > peak {
                    scratch.add_non_spillable(bytes - peak)?;
                    peak = bytes;
                }
            }
        }
        scratch.add_non_spillable(128 + self.state.bytes().saturating_mul(3))?;
        let union = self.state.union();
        let result = match self.state {
            State::Line(line) => line.finish()?,
            State::Union(g) => g.expect("at least one geometry"),
        };
        fold::output(Geometry::new(srid, result), union)
    }
    fn heap_bytes(&self) -> usize {
        self.state.bytes()
            + self.payload
            + self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.fields.capacity() * std::mem::size_of::<SortField>()
    }
    fn merge_from(&mut self, other: Box<dyn std::any::Any + Send>) {
        if self.merge_error.is_none() {
            self.merge_error = self
                .combine(*other.downcast::<Self>().expect("spatial fold type"))
                .err();
        }
    }
    fn clone_box(&self) -> Box<dyn Accumulator> {
        Box::new(self.clone())
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use std::sync::Arc;
    use wodenbase_geo::Coord;

    fn point(x: f64, srid: u32) -> Value {
        Value::Geometry(
            write_geometry(&Geometry::new(srid, Geom::Point(Coord { x, y: 0. }))).unwrap(),
        )
    }
    fn ordered() -> Box<SpatialFold> {
        Box::new(SpatialFold::new(
            false,
            vec![SortField {
                ascending: true,
                nulls_first: true,
                collation_id: None,
            }],
        ))
    }
    #[test]
    fn spatial_fold_partial_order_budget_and_cancel() {
        let mut parts = [ordered(), ordered()];
        for i in (0..64).rev() {
            parts[i % 2]
                .update_ordered(point(i as f64, 0), vec![Value::Int(i as i64)])
                .unwrap();
        }
        let [mut a, b] = parts;
        a.merge_from(b.into_any());
        assert!(
            a.heap_bytes() >= 64 * (std::mem::size_of::<Entry>() + std::mem::size_of::<Value>())
        );
        let budget = Arc::new(MemBudget::new(128));
        assert!(with_query_budget(budget.clone(), || a.clone_box().finalize()).is_err());
        assert_eq!(budget.used(), 0);
        let v = a.clone_box().finalize().unwrap();
        let g = crate::engine::geo::sql::geom_value(&v, "ST_MakeLine").unwrap();
        assert_eq!(
            g.geom,
            Geom::LineString((0..64).map(|i| Coord { x: i as f64, y: 0. }).collect())
        );
        let cancel = crate::engine::cancel::CancellationSnapshot::capture();
        cancel.cancel_local();
        let _guard = cancel.enter();
        assert_eq!(a.finalize().unwrap_err().code(), 1317);
    }
    #[test]
    fn spatial_fold_partial_boundaries_and_srid_failure() {
        for union in [true, false] {
            let mut a = Box::new(SpatialFold::new(union, Vec::new()));
            let mut b = a.clone_box();
            a.update(point(1., 0)).unwrap();
            b.update(point(2., 3857)).unwrap();
            a.merge_from(b.into_any());
            let mut parent = Box::new(SpatialFold::new(union, Vec::new()));
            parent.merge_from(a.into_any());
            assert_eq!(parent.finalize().unwrap_err().code(), 3033);
        }
        let mut a = Box::new(SpatialFold::new(false, Vec::new()));
        let mut b = a.clone_box();
        a.update(point(1., 0)).unwrap();
        let v = vec![Coord { x: 1., y: 0. }, Coord { x: 2., y: 0. }];
        b.update(Value::Geometry(
            write_geometry(&Geometry::new(0, Geom::LineString(v.clone()))).unwrap(),
        ))
        .unwrap();
        b.update(point(2., 0)).unwrap();
        a.merge_from(b.into_any());
        let g = crate::engine::geo::sql::geom_value(&a.finalize().unwrap(), "ST_MakeLine").unwrap();
        assert_eq!(g.geom, Geom::LineString(vec![v[0], v[1], v[1]]));
    }
}
