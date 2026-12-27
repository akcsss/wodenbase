//! Reusable storage for a batch of POINTs and integer columns. The
//! ordinary storage sink handles layout changes and default values.
use super::*;
use crate::engine::executor::vec::batch::ColumnAccumulator;
use crate::engine::executor::vec::bitmap::Bitmap;
use crate::types::ColumnType;

pub(super) struct PointBatch {
    pub lanes: Vec<ColumnAccumulator>,
    _charge: ScopedCharge,
}

impl PointBatch {
    pub fn new(schema: &TableSchema, columns: &[usize]) -> Result<Self, QueryError> {
        let mut charge = ScopedCharge::new(0);
        let bytes = columns.len() * (std::mem::size_of::<ColumnAccumulator>() + 8)
            + (columns.len() - 1) * BATCH_ROWS * 8
            + (BATCH_ROWS + 1) * 4
            + BATCH_ROWS * 25;
        charge.add_non_spillable(bytes)?;
        let mut lanes = Vec::with_capacity(columns.len());
        lanes.push(ColumnAccumulator::Geometry {
            offsets: {
                let mut offsets = Vec::with_capacity(BATCH_ROWS + 1);
                offsets.push(0);
                offsets
            },
            data: Vec::with_capacity(25 * BATCH_ROWS),
            nulls: Bitmap::new_all_valid(BATCH_ROWS),
            any_null: false,
        });
        for &column in &columns[1..] {
            lanes.push(if schema.columns[column].unsigned {
                ColumnAccumulator::U64 {
                    data: Vec::with_capacity(BATCH_ROWS),
                    nulls: Bitmap::new_all_valid(BATCH_ROWS),
                    any_null: false,
                }
            } else {
                ColumnAccumulator::for_type(ColumnType::LongLong, BATCH_ROWS)
            });
        }
        Ok(Self {
            lanes,
            _charge: charge,
        })
    }

    pub fn clear(&mut self) {
        for lane in &mut self.lanes {
            let (valid, dirty) = match lane {
                ColumnAccumulator::Geometry {
                    offsets,
                    data,
                    nulls,
                    any_null,
                } => {
                    offsets.truncate(1);
                    data.clear();
                    (nulls, any_null)
                }
                ColumnAccumulator::I64 {
                    data,
                    nulls,
                    any_null,
                } => {
                    data.clear();
                    (nulls, any_null)
                }
                ColumnAccumulator::U64 {
                    data,
                    nulls,
                    any_null,
                } => {
                    data.clear();
                    (nulls, any_null)
                }
                _ => unreachable!(),
            };
            if *dirty {
                valid.fill_true(BATCH_ROWS);
                *dirty = false;
            }
        }
    }

    pub fn points(&self) -> Option<(&[u32], &[u8])> {
        match &self.lanes[0] {
            ColumnAccumulator::Geometry {
                offsets,
                data,
                any_null: false,
                ..
            } => Some((offsets, data)),
            _ => None,
        }
    }

    #[inline]
    pub fn integer(&self, column: usize, row: usize) -> Value {
        match &self.lanes[column] {
            ColumnAccumulator::I64 {
                data,
                nulls,
                any_null,
            } => {
                if *any_null && !nulls.get(row) {
                    Value::Null
                } else {
                    Value::Int(data[row])
                }
            }
            ColumnAccumulator::U64 {
                data,
                nulls,
                any_null,
            } => {
                if *any_null && !nulls.get(row) {
                    Value::Null
                } else {
                    Value::UInt(data[row])
                }
            }
            _ => unreachable!(),
        }
    }
}
