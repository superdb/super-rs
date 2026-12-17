//! The merge of a partition's objects on the table's sort key.
//!
//! Go merges the object scanners of a partition with its merge operator,
//! a goroutine per object.  A partition can hold thousands of overlapping
//! objects, and an OS thread (and an open file) per object runs into the
//! process's limits, so this merge runs on the caller's thread and opens
//! an object only when its values may come next: objects are opened in
//! the order of their first keys (in the table's order), an object when
//! its first key comes before the next value of the open ones (or, for
//! ties, when it would take the tie or the table has more than one sort
//! key), and each is closed at its end.  The order of the output is that
//! of Go's merge: by the sort keys and then by the object's position.

use std::cmp::Ordering;
use std::sync::Arc;

use superdb::Value;
use superdb_runtime::context::Context;
use superdb_runtime::error::Result;
use superdb_runtime::expr::BoxEval;
use superdb_runtime::expr::sortcmp::{Comparator, SortKeys};
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_vector::{Any, Dynamic, pick, stitch_vec, to_value};

use crate::extent::ValueCompare;

/// The most values in a vector the merge returns.
const MAX_TAGS: usize = 2048;

/// Opens an object's scanner.
pub(crate) type Open = Box<dyn FnOnce() -> Result<BoxPuller> + Send>;

/// An object to merge: its first key in the table's order (none for a
/// table without a sort key) and how to open it.
pub(crate) struct Source {
    pub first: Option<Value>,
    pub open: Open,
}

/// The primary sort key, used to decide when to open an object.
pub(crate) struct PrimaryKey {
    /// Evaluates the key of each value.
    pub eval: BoxEval,
    /// Compares keys in the table's order.
    pub cmp: ValueCompare,
    /// The table has other sort keys, so an object whose first key equals
    /// the next value's may hold a value that comes before it.
    pub more: bool,
}

struct Parent {
    tag: u32,
    first: Option<Value>,
    open: Option<Open>,
    puller: Option<BoxPuller>,
    vec: Option<Any>,
    keys: Option<SortKeys>,
    /// The primary key of each value of `vec`, evaluated while objects
    /// remain to be opened.
    primary: Option<Any>,
    off: u32,
    last_off: u32,
}

/// Merges objects on the table's sort key on the caller's thread.
pub(crate) struct ObjectMerge {
    cmp: Comparator,
    primary: Option<PrimaryKey>,
    parents: Vec<Parent>,
    /// The indexes of the parents not yet opened, in the order to open
    /// them, last first.
    unopened: Vec<usize>,
    /// The open parents that have a vector, as a binary heap.
    heap: Vec<usize>,
    done: bool,
}

impl ObjectMerge {
    pub(crate) fn new(
        _rctx: &Arc<Context>,
        sources: Vec<Source>,
        cmp: Comparator,
        primary: Option<PrimaryKey>,
    ) -> ObjectMerge {
        let parents: Vec<Parent> = sources
            .into_iter()
            .enumerate()
            .map(|(tag, s)| Parent {
                tag: tag as u32,
                first: s.first,
                open: Some(s.open),
                puller: None,
                vec: None,
                keys: None,
                primary: None,
                off: 0,
                last_off: 0,
            })
            .collect();
        let mut unopened: Vec<usize> = (0..parents.len()).collect();
        if let Some(p) = &primary {
            // Stable, so objects with equal first keys open in position
            // order.
            unopened.sort_by(|&a, &b| match (&parents[a].first, &parents[b].first) {
                (Some(a), Some(b)) => p.cmp.compare(a, b),
                _ => Ordering::Equal,
            });
        }
        unopened.reverse();
        ObjectMerge {
            cmp,
            primary,
            parents,
            unopened,
            heap: Vec::new(),
            done: false,
        }
    }

    /// Whether the next unopened object must be opened before the value at
    /// the top of the heap is taken.
    fn must_open(&mut self) -> Result<bool> {
        let Some(&next) = self.unopened.last() else {
            return Ok(false);
        };
        let Some(&top) = self.heap.first() else {
            return Ok(true);
        };
        let Some(pk) = &mut self.primary else {
            return Ok(false);
        };
        let Some(first) = self.parents[next].first.clone() else {
            return Ok(true);
        };
        let p = &mut self.parents[top];
        if p.primary.is_none() {
            p.primary = Some(pk.eval.eval(p.vec.as_ref().expect("in heap")));
        }
        let key = to_value(p.primary.as_ref().expect("evaluated"), p.off)?;
        Ok(match pk.cmp.compare(&first, &key) {
            Ordering::Less => true,
            Ordering::Equal => pk.more || self.parents[next].tag < self.parents[top].tag,
            Ordering::Greater => false,
        })
    }

    /// Opens the objects whose values may come next.
    fn open_needed(&mut self) -> Result<()> {
        while self.must_open()? {
            let i = self.unopened.pop().expect("an unopened object");
            let open = self.parents[i].open.take().expect("not opened");
            self.parents[i].puller = Some(open()?);
            if self.replenish(i)? {
                self.heap_push(i);
            }
        }
        Ok(())
    }

    /// Takes parent `i`'s next vector.  Returns false at its end, when its
    /// scanner is closed.
    fn replenish(&mut self, i: usize) -> Result<bool> {
        loop {
            let p = &mut self.parents[i];
            let Some(puller) = &mut p.puller else {
                return Ok(false);
            };
            match puller.pull(false) {
                Ok(Some(vec)) if vec.is_empty() => continue,
                Ok(Some(vec)) => {
                    p.keys = Some(self.cmp.eval(&vec));
                    p.vec = Some(vec);
                    p.primary = None;
                    p.off = 0;
                    p.last_off = 0;
                    return Ok(true);
                }
                Ok(None) => {
                    p.puller = None;
                    p.vec = None;
                    p.keys = None;
                    p.primary = None;
                    return Ok(false);
                }
                Err(e) => {
                    p.puller = None;
                    return Err(e);
                }
            }
        }
    }

    fn less(&self, i: usize, j: usize) -> bool {
        let (a, b) = (&self.parents[self.heap[i]], &self.parents[self.heap[j]]);
        let (ka, kb) = (
            a.keys.as_ref().expect("in heap"),
            b.keys.as_ref().expect("in heap"),
        );
        match self.cmp.compare(ka, a.off, kb, b.off) {
            Ordering::Equal => a.tag < b.tag,
            c => c == Ordering::Less,
        }
    }

    fn heap_push(&mut self, parent: usize) {
        self.heap.push(parent);
        let mut j = self.heap.len() - 1;
        while j > 0 {
            let i = (j - 1) / 2;
            if !self.less(j, i) {
                break;
            }
            self.heap.swap(i, j);
            j = i;
        }
    }

    fn heap_pop(&mut self) {
        let last = self.heap.len() - 1;
        self.heap.swap(0, last);
        self.heap.pop();
        if !self.heap.is_empty() {
            self.sift_down(0);
        }
    }

    fn sift_down(&mut self, mut i: usize) {
        let n = self.heap.len();
        loop {
            let left = 2 * i + 1;
            if left >= n {
                return;
            }
            let mut j = left;
            if left + 1 < n && self.less(left + 1, left) {
                j = left + 1;
            }
            if !self.less(j, i) {
                return;
            }
            self.heap.swap(i, j);
            i = j;
        }
    }

    /// The values taken from each parent since the last output, as one
    /// vector in the order of `tags`.
    fn views(&mut self, tags: Vec<u32>) -> Any {
        let mut views = Vec::new();
        let mut renumber = vec![0u32; self.parents.len()];
        for (i, p) in self.parents.iter_mut().enumerate() {
            let Some(vec) = &p.vec else {
                continue;
            };
            if p.off == p.last_off {
                continue;
            }
            let view = if p.last_off == 0 && p.off == vec.len() {
                vec.clone()
            } else {
                let index: Vec<u32> = (p.last_off..p.off).collect();
                pick(vec, &index)
            };
            renumber[i] = views.len() as u32;
            views.push(view);
            p.last_off = p.off;
        }
        if views.len() == 1 {
            return views.pop().expect("one view");
        }
        let tags = tags.into_iter().map(|t| renumber[t as usize]).collect();
        stitch_vec(&Dynamic::new(tags, views).into())
    }

    fn finish(&mut self) -> Result<()> {
        self.done = true;
        self.heap.clear();
        self.unopened.clear();
        let mut err = None;
        for p in &mut self.parents {
            p.vec = None;
            p.keys = None;
            p.primary = None;
            p.open = None;
            if let Some(mut puller) = p.puller.take()
                && let Err(e) = puller.pull(true)
            {
                err.get_or_insert(e);
            }
        }
        err.map_or(Ok(()), Err)
    }

    fn next(&mut self) -> Result<Option<Any>> {
        self.open_needed()?;
        if self.heap.is_empty() {
            return Ok(None);
        }
        let mut tags = Vec::with_capacity(MAX_TAGS);
        loop {
            let top = self.heap[0];
            let p = &mut self.parents[top];
            p.off += 1;
            tags.push(p.tag);
            let end_of_vector = p.off >= p.vec.as_ref().expect("in heap").len();
            if end_of_vector || tags.len() == MAX_TAGS {
                // Views must be made before a vector is replaced.
                let out = self.views(std::mem::take(&mut tags));
                if end_of_vector {
                    if self.replenish(top)? {
                        self.sift_down(0);
                    } else {
                        self.heap_pop();
                    }
                } else {
                    self.sift_down(0);
                }
                return Ok(Some(out));
            }
            self.sift_down(0);
            if !self.unopened.is_empty() {
                self.open_needed()?;
            }
        }
    }
}

impl Puller for ObjectMerge {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if self.done {
            return Ok(None);
        }
        if done {
            self.finish()?;
            return Ok(None);
        }
        match self.next() {
            Ok(Some(vec)) => Ok(Some(vec)),
            Ok(None) => {
                self.done = true;
                Ok(None)
            }
            Err(e) => {
                let _ = self.finish();
                Err(e)
            }
        }
    }
}
