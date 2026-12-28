//! Execution-local acceleration for scalar projections with small input domains.
use super::*;
use crate::engine::api::statement_warning_count;

const SLOTS: usize = 4096;

// Exact keys: the same bit pattern in different SQL lanes is not equivalent.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct Key {
    lanes: [i64; 3],
    tags: u8,
}

impl Key {
    fn read(columns: &[usize], row: &dyn RowSource) -> Option<(usize, Self)> {
        let mut key = Self::default();
        let mut hash: u64 = 0;
        for (i, &column) in columns.iter().enumerate() {
            let (tag, value) = match row.value_ref(column)? {
                Value::Int(n) => (0, *n),
                Value::UInt(n) => (1, *n as i64),
                Value::Date(n) => (2, *n as i64),
                Value::DateTime(n) => (3, *n),
                _ => return None,
            };
            key.lanes[i] = value;
            key.tags |= tag << (2 * i);
            hash = (hash ^ value as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        Some(((hash >> (64 - SLOTS.ilog2())) as usize, key))
    }
}

pub(super) struct Lookup {
    slots: Vec<Option<(Key, Value)>>,
    memory: ScopedCharge,
    warmup: usize,
}

impl Lookup {
    pub(super) fn new(expr: &Expr, program: &ExprProgram) -> Option<Self> {
        use crate::engine::builtin_catalog::CostClass;
        // Date/time expressions often repeat across a fan-out. Only memoize
        // pure scalar trees with captured session settings. Never cache a
        // diagnostic, a failed conversion, or a heap-backed value.
        if !matches!(program.referenced_columns().len(), 1..=3) {
            return None;
        }
        let mut temporal = false;
        crate::parser::visit::try_inspect_value_expr(expr, |node| {
            match node {
                Expr::Function { name, args, .. } => {
                    match crate::engine::cbo::function_cost::function_class(
                        &name.to_ascii_uppercase(),
                    ) {
                        CostClass::DateTimeImmutable => temporal = true,
                        CostClass::CheapString | CostClass::IntegerArith
                            if crate::engine::expr_program::FunctionRegistry::global()
                                .deterministic_call(name, args.len()) => {}
                        _ => return Err(()),
                    }
                }
                Expr::Literal(_)
                | Expr::BoundValue(_)
                | Expr::Placeholder(_)
                | Expr::Identifier(_)
                | Expr::CompoundIdentifier(_)
                | Expr::Case { .. }
                | Expr::Binary { .. }
                | Expr::Unary { .. }
                | Expr::IsNull(_)
                | Expr::IsNotNull(_) => {}
                _ => return Err(()),
            }
            Ok(true)
        })
        .ok()?;
        if !temporal {
            return None;
        }
        Some(Self {
            slots: Vec::new(),
            memory: ScopedCharge::tracked(),
            warmup: 256,
        })
    }

    // Small queries need no dictionary. A failed optional reservation leaves
    // this projection on the regular evaluator for the rest of the scan.
    fn open(&mut self) -> bool {
        if self.warmup == 0 {
            return false;
        }
        self.warmup -= 1;
        if self.warmup != 0 {
            return false;
        }
        let bytes = SLOTS * std::mem::size_of::<Option<(Key, Value)>>();
        if !self.memory.add_within(bytes, self.memory.remaining() / 32) {
            return false;
        }
        if self.slots.try_reserve_exact(SLOTS).is_err() {
            self.memory.release_bytes(bytes);
            return false;
        }
        self.slots.resize_with(SLOTS, || None);
        true
    }

    pub(super) fn eval(
        &mut self,
        program: &ExprProgram,
        row: &dyn RowSource,
        scratch: &mut EvalScratch,
    ) -> Result<Value, QueryError> {
        if self.slots.is_empty() && !self.open() {
            return program.eval_source(row, scratch);
        }
        let Some((slot, key)) = Key::read(program.referenced_columns(), row) else {
            return program.eval_source(row, scratch);
        };
        // Limit collision work for high-cardinality inputs. An occupied
        // probe sequence can evict the home slot without affecting results.
        let mut target = slot;
        for probe in 0..4 {
            let index = (slot + probe) & (SLOTS - 1);
            match &self.slots[index] {
                Some((old, value)) if *old == key => return Ok(value.clone()),
                None => {
                    target = index;
                    break;
                }
                _ => {}
            }
        }
        let before = statement_warning_count();
        let result = program.eval_source(row, scratch)?;
        if matches!(
            result,
            Value::Int(_) | Value::UInt(_) | Value::Date(_) | Value::DateTime(_) | Value::Time(_)
        ) && before == statement_warning_count()
        {
            self.slots[target] = Some((key, result.clone()));
        }
        Ok(result)
    }
}
