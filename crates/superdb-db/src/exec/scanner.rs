//! The scanner of a compaction's data objects (Go's `NewObjectScanner`:
//! a lister of the objects, a slicer and a table scanner).
//!
//! Go lists the objects in the table's order, groups the objects whose key
//! ranges overlap into slices, and merges each slice's values on the
//! table's sort key, so the values come out in sort order.  This does the
//! same, reading each object's values with the BSUP reader and merging a
//! slice of overlapping objects with a stable sort on the sort key (as a
//! merge that takes equal keys from the earlier object would).  The
//! runtime's table scan (P4-4a) will read objects as vectors; until then
//! this is value-based, which is correct but slower.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::Arc;

use superdb::Value;
use superdb_dag::Which;
use superdb_runtime::context::Context;
use superdb_runtime::vio::Puller;
use superdb_vector::{Any, from_values};

use crate::commits::{DataObject, to_objects};
use crate::data::{Object, sort_objects};
use crate::error::{Error, Result};
use crate::extent::Span;
use crate::table::Table;
use crate::writer::sort_comparator;

/// The most values in a vector the scanner returns.
const BATCH_VALUES: usize = 2048;

/// A puller of the values of some of a table's data objects, in the
/// table's sort order.
pub(super) struct ObjectScanner {
    rctx: Arc<Context>,
    table: Table,
    /// The slices still to read: groups of objects whose key ranges
    /// overlap, in the table's order.
    slices: VecDeque<Vec<Object>>,
    /// The values of the slice being returned.
    vals: VecDeque<Value>,
}

impl ObjectScanner {
    pub(super) fn new(rctx: &Arc<Context>, table: Table, objects: &[DataObject]) -> ObjectScanner {
        let mut objects = to_objects(objects);
        let order = table.order();
        sort_objects(&mut objects, order);
        let mut slices: VecDeque<Vec<Object>> = VecDeque::new();
        if table.config.sort_keys.is_empty() {
            // Without a sort key, the objects are read one after another.
            slices.extend(objects.into_iter().map(|o| vec![o]));
        } else {
            // Whether key ranges overlap doesn't depend on the order, so
            // spans are ascending whatever the table's order.
            let mut span: Option<Span> = None;
            for o in objects {
                match &mut span {
                    Some(s) if s.overlaps_range(&o.min, &o.max) => {
                        s.extend(&o.min);
                        s.extend(&o.max);
                        slices.back_mut().expect("a slice").push(o);
                    }
                    _ => {
                        span = Some(Span::from_order(o.min.clone(), o.max.clone(), Which::Asc));
                        slices.push_back(vec![o]);
                    }
                }
            }
        }
        ObjectScanner {
            rctx: rctx.clone(),
            table,
            slices,
            vals: VecDeque::new(),
        }
    }

    /// Reads the values of `slice`, in sort order.
    fn read_slice(&self, slice: &[Object]) -> Result<Vec<Value>> {
        let mut vals = Vec::new();
        for o in slice {
            self.rctx.err()?;
            read_object(&self.table, o, &mut vals)?;
        }
        if slice.len() < 2 || vals.is_empty() {
            return Ok(vals);
        }
        let vec = from_values(&self.rctx.sctx, &vals).expect("values");
        let mut cmp = sort_comparator(&self.rctx, &self.table.config.sort_keys);
        let keys = cmp.eval(&vec);
        let mut index: Vec<u32> = (0..vals.len() as u32).collect();
        // A stable sort keeps the values of equal keys in object order.
        index.sort_by(|&a, &b| cmp.compare(&keys, a, &keys, b));
        let mut vals: Vec<Option<Value>> = vals.into_iter().map(Some).collect();
        Ok(index
            .iter()
            .map(|&k| vals[k as usize].take().expect("each value once"))
            .collect())
    }
}

/// Appends the values of data object `o` to `vals`.
fn read_object(table: &Table, o: &Object, vals: &mut Vec<Value>) -> Result<()> {
    let mut b = Vec::new();
    table
        .open_object(o)?
        .read_to_end(&mut b)
        .map_err(|e| Error::other(e.to_string()))?;
    let mut r = superdb::bsup::Reader::new(&b[..]);
    while let Some(v) = r.next_value().map_err(|e| Error::other(e.to_string()))? {
        vals.push(v);
    }
    Ok(())
}

impl Puller for ObjectScanner {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        if done {
            self.slices.clear();
            self.vals.clear();
            return Ok(None);
        }
        while self.vals.is_empty() {
            let Some(slice) = self.slices.pop_front() else {
                return Ok(None);
            };
            self.vals = self.read_slice(&slice)?.into();
        }
        let n = self.vals.len().min(BATCH_VALUES);
        let batch: Vec<Value> = self.vals.drain(..n).collect();
        Ok(from_values(&self.rctx.sctx, &batch))
    }
}
