//! A small constant document can be replayed after its first complete scan.
//! Never speculate past the current element or pre-open an empty join.
use super::*;
use crate::engine::api::statement_warning_count;
use crate::engine::executor::mem_budget::estimate_row_bytes;
use crate::parser::JsonTableOnResponse;

pub(super) fn closed_source(source: &JsonTableSource) -> bool {
    fn columns_are_static(columns: &[JsonTableColumnDef]) -> bool {
        columns.iter().all(|column| match column {
            JsonTableColumnDef::Ordinality { .. } => true,
            JsonTableColumnDef::Named {
                on_empty, on_error, ..
            } => {
                !matches!(on_empty, JsonTableOnResponse::Default(_))
                    && !matches!(on_error, JsonTableOnResponse::Default(_))
            }
            JsonTableColumnDef::Nested { columns, .. } => columns_are_static(columns),
        })
    }
    // Restrict constructors to closed trees. In particular deterministic
    // expressions may still reference an outer column or a session variable.
    columns_are_static(&source.columns)
        && crate::parser::visit::try_inspect_value_expr(&source.expr, |node| match node {
            Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_) => Ok(true),
            Expr::Function {
                name,
                distinct: false,
                ..
            } if name.eq_ignore_ascii_case("JSON_ARRAY")
                || name.eq_ignore_ascii_case("JSON_OBJECT") =>
            {
                Ok(true)
            }
            _ => Err(()),
        })
        .is_ok()
}

struct Replay {
    rows: Vec<Vec<Value>>,
    memory: ScopedCharge,
    cap: usize,
    position: Option<usize>,
    has_timestamp: bool,
}

impl Replay {
    fn retain(&mut self, values: &[Value]) -> bool {
        // Cover spare vector slots as well as the retained values. Abandon
        // this optional optimization on a recoverable admission miss.
        let growth = if self.rows.len() == self.rows.capacity() {
            self.rows.capacity().max(4)
        } else {
            0
        };
        let bytes = estimate_row_bytes(values)
            .saturating_add(growth.saturating_mul(std::mem::size_of::<Vec<Value>>()));
        if !self.memory.add_within(bytes, self.cap) || self.rows.try_reserve_exact(growth).is_err()
        {
            return false;
        }
        self.has_timestamp |= values.iter().any(|v| matches!(v, Value::Timestamp(_)));
        self.rows.push(values.to_vec());
        true
    }
}

pub(super) struct Documents {
    input: TableInput,
    active: Option<JsonTableRows>,
    replay: Option<Replay>,
}

impl Documents {
    pub(super) fn new(input: TableInput, source: &JsonTableSource) -> Self {
        let replay = closed_source(source).then(|| {
            let memory = ScopedCharge::tracked();
            let cap = (memory.remaining() / 16).min(64 * 1024);
            Replay {
                rows: Vec::new(),
                memory,
                cap,
                position: None,
                has_timestamp: false,
            }
        });
        Self {
            input,
            active: None,
            replay,
        }
    }

    pub(super) fn start(
        &mut self,
        source: &JsonTableSource,
        left: &PlanRow,
        columns: &[Column],
    ) -> Result<(), QueryError> {
        if let Some(position) = self.replay.as_mut().and_then(|r| r.position.as_mut()) {
            *position = 0;
            return Ok(());
        }
        let before = self.replay.as_ref().map(|_| statement_warning_count());
        self.active = Some(self.input.rows(source, left, columns)?);
        if before.is_some_and(|n| n != statement_warning_count()) {
            self.replay = None;
        }
        Ok(())
    }

    pub(super) fn next(
        &mut self,
        source: &JsonTableSource,
    ) -> Result<Option<Vec<Value>>, QueryError> {
        if let Some(replay) = &mut self.replay {
            if let Some(pos) = &mut replay.position {
                crate::engine::cancel::check_cancelled()?;
                let row = replay.rows.get(*pos);
                *pos += usize::from(row.is_some());
                return Ok(row.cloned());
            }
        }
        let before = self.replay.as_ref().map(|_| statement_warning_count());
        let row = self.active.as_mut().expect("open document").next(source)?;
        if let Some(replay) = &mut self.replay {
            if before != Some(statement_warning_count())
                || row.as_ref().is_some_and(|v| !replay.retain(v))
            {
                self.replay = None;
            } else if row.is_none() {
                replay.position = Some(0);
            }
        }
        if row.is_none() {
            self.active = None;
        }
        Ok(row)
    }

    pub(super) fn repeated(&mut self) -> Option<(&[Vec<Value>], &mut usize)> {
        let replay = self.replay.as_mut()?;
        if replay.has_timestamp || !(2..=512).contains(&replay.rows.len()) {
            return None;
        }
        Some((&replay.rows, replay.position.as_mut()?))
    }

    pub(super) fn last_flat_match(&self) -> bool {
        if let Some(replay) = &self.replay {
            if let Some(pos) = replay.position {
                return pos == replay.rows.len();
            }
        }
        matches!(&self.active, Some(JsonTableRows::Document(d))
            if d.level.parent.is_none() && d.level.matches.len()==0 && d.level.payload.is_empty())
    }
}
