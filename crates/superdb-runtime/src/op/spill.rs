//! Spilling a sort to disk: an external merge sort (Go's
//! `runtime/sam/op/spill`: `merge.go`, `file.go` and `peeker.go`).
//!
//! A [`MergeSort`] writes "runs", files of values in sorted order, to a
//! temporary directory, then reads them back a chunk at a time and merges
//! them.  As in Go, a run is BSUP, here of column frames: each chunk of a
//! run is a frame, encoded from the sorted vector and read back as a
//! vector.  The merge picks its output from the runs' chunks.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use superdb::bsup::Stream;
use superdb_vector::bsup::{WriterOpts, new_writer};
use superdb_vector::{Any, pick};

use crate::bsupio::{self, Pushdown};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::sortcmp::{Comparator, SortKeys};
use crate::op::sort::gather;
use crate::vio::Puller;

/// The prefix of the name of the temporary directory (Go's `TempPrefix`).
const TEMP_PREFIX: &str = "super-spill-";

/// The most values in a chunk of a run, and in a vector that
/// [`MergeSort::next`] returns.
const CHUNK_VALUES: usize = 8192;
/// The bounds of the bytes of memory of the values of a chunk (see
/// [`chunk_bytes`]).
const MIN_CHUNK_BYTES: usize = 4 << 20;
const MAX_CHUNK_BYTES: usize = 16 << 20;

/// About the most bytes of memory of the values in a chunk, or in a
/// vector [`MergeSort::next`] returns, for a sort that holds `mem_max`
/// bytes in memory (a larger value is a chunk of its own).  A chunk is a
/// frame of a run, and each frame costs a lot for values of many columns
/// (frames of 1 MiB of records of 500 columns took twice as long to
/// write as frames of 16 MiB), while the merge holds a chunk of each run
/// in memory.
pub(crate) fn chunk_bytes(mem_max: usize) -> usize {
    (mem_max / 8).clamp(MIN_CHUNK_BYTES, MAX_CHUNK_BYTES)
}

/// An external merge sort (Go's `MergeSort`).  Dropping it removes its
/// files.
pub(crate) struct MergeSort {
    rctx: Arc<Context>,
    /// About the most bytes of memory of a chunk.
    chunk_bytes: usize,
    dir: PathBuf,
    /// The number of runs written (Go's `nspill`).
    nspill: usize,
    runs: Vec<Run>,
    /// The runs with a value, as a binary heap ordered by [`less`].
    heap: Vec<usize>,
}

/// A run being read back (Go's `peeker`).
struct Run {
    reader: bsupio::Reader,
    /// The values read but not yet merged, and their sort keys.
    chunk: Any,
    keys: SortKeys,
    pos: u32,
    /// About the bytes of memory of each value of the chunk.
    row_bytes: usize,
    /// The chunk's index in the sources of the vector being merged, if
    /// it's one of them.
    source: Option<u32>,
    /// The order in which the run was written, which keeps the merge
    /// stable.
    ordinal: usize,
}

impl MergeSort {
    /// Creates a temporary directory for the runs (Go's `NewMergeSort`),
    /// whose chunks hold about `chunk_bytes` of values each.
    pub(crate) fn new(rctx: &Arc<Context>, chunk_bytes: usize) -> Result<MergeSort> {
        Ok(MergeSort {
            rctx: rctx.clone(),
            chunk_bytes,
            dir: temp_dir()?,
            nspill: 0,
            runs: Vec::new(),
            heap: Vec::new(),
        })
    }

    /// The temporary directory of the runs.
    #[cfg(test)]
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Writes the values of `vec`, which are in sorted order and take
    /// about `row_bytes` of memory each, as a run of column frames, or,
    /// if they can't be encoded as columns (e.g., values nested nearly as
    /// deeply as values may be, whose vectors nest more deeply than a
    /// column frame may), of row frames, as Go writes its runs.
    pub(crate) fn write_run(&mut self, vec: &Any, row_bytes: usize) -> Result<()> {
        if vec.is_empty() {
            return Ok(());
        }
        let path = self.dir.join(self.nspill.to_string());
        let chunk = (self.chunk_bytes / row_bytes.max(1)).clamp(1, CHUNK_VALUES);
        if write_frames(&path, vec, chunk, false).is_err() {
            write_frames(&path, vec, chunk, true)?;
        }
        self.nspill += 1;
        Ok(())
    }

    /// Opens the runs to merge them.  The runs keep their sort keys as
    /// `cmp` evaluates them.
    pub(crate) fn start_merge(&mut self, cmp: &mut Comparator) -> Result<()> {
        for ordinal in 0..self.nspill {
            let file = File::open(self.dir.join(ordinal.to_string())).map_err(spill_err)?;
            let frames = Box::new(Stream::new(BufReader::new(file)));
            let mut reader = bsupio::Reader::from_frames(&self.rctx, frames, Pushdown::default());
            let Some(chunk) = next_chunk(&mut reader)? else {
                continue;
            };
            let keys = cmp.eval(&chunk);
            self.runs.push(Run {
                reader,
                row_bytes: row_bytes(&chunk),
                chunk,
                keys,
                pos: 0,
                source: None,
                ordinal,
            });
            let i = self.runs.len() - 1;
            self.heap_push(cmp, i);
        }
        Ok(())
    }

    /// Returns the next vector of merged values, or `None` once all have
    /// been (Go's `Read`, a vector at a time): a gather from the chunks
    /// of the runs.
    pub(crate) fn next(&mut self, cmp: &mut Comparator) -> Result<Option<Any>> {
        // The chunks the values come from, and the (chunk, slot) of each.
        let mut sources: Vec<Any> = Vec::new();
        let mut rows: Vec<(u32, u32)> = Vec::new();
        let mut nbytes = 0;
        for run in &mut self.runs {
            run.source = None;
        }
        while rows.len() < CHUNK_VALUES && nbytes < self.chunk_bytes {
            let Some(&i) = self.heap.first() else {
                break;
            };
            let run = &mut self.runs[i];
            let source = *run.source.get_or_insert_with(|| {
                sources.push(run.chunk.clone());
                (sources.len() - 1) as u32
            });
            rows.push((source, run.pos));
            nbytes += run.row_bytes;
            run.pos += 1;
            if run.pos < run.chunk.len() {
                self.fix_first(cmp);
                continue;
            }
            match next_chunk(&mut run.reader)? {
                Some(chunk) => {
                    run.keys = cmp.eval(&chunk);
                    run.row_bytes = row_bytes(&chunk);
                    run.chunk = chunk;
                    run.pos = 0;
                    run.source = None;
                    self.fix_first(cmp);
                }
                None => self.heap_pop(cmp),
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let sources: Vec<&Any> = sources.iter().collect();
        Ok(Some(gather(&sources, &rows)))
    }

    /// Go's `Less`: by the sort keys, then by the order of the runs.
    fn less(&self, cmp: &Comparator, i: usize, j: usize) -> bool {
        let (a, b) = (&self.runs[i], &self.runs[j]);
        match cmp.compare(&a.keys, a.pos, &b.keys, b.pos) {
            std::cmp::Ordering::Equal => a.ordinal < b.ordinal,
            o => o.is_lt(),
        }
    }

    // The heap operations are Go's container/heap, step for step, since
    // with comparisons that aren't transitive (see stable_sort in
    // sort.rs) the order of the merge depends on them.

    /// Go's `heap.Push`.
    fn heap_push(&mut self, cmp: &Comparator, run: usize) {
        self.heap.push(run);
        self.up(cmp, self.heap.len() - 1);
    }

    /// Go's `heap.Pop`, discarding the run.
    fn heap_pop(&mut self, cmp: &Comparator) {
        let n = self.heap.len() - 1;
        self.heap.swap(0, n);
        self.down(cmp, 0, n);
        self.heap.pop();
    }

    /// Go's `heap.Fix` of the first run.
    fn fix_first(&mut self, cmp: &Comparator) {
        let n = self.heap.len();
        if !self.down(cmp, 0, n) {
            self.up(cmp, 0);
        }
    }

    /// Go's `up`.
    fn up(&mut self, cmp: &Comparator, mut j: usize) {
        while j > 0 {
            let i = (j - 1) / 2;
            if !self.less(cmp, self.heap[j], self.heap[i]) {
                break;
            }
            self.heap.swap(i, j);
            j = i;
        }
    }

    /// Go's `down`: reports whether the run at `i0` moved.
    fn down(&mut self, cmp: &Comparator, i0: usize, n: usize) -> bool {
        let mut i = i0;
        loop {
            let j1 = 2 * i + 1;
            if j1 >= n {
                break;
            }
            let mut j = j1;
            let j2 = j1 + 1;
            if j2 < n && self.less(cmp, self.heap[j2], self.heap[j1]) {
                j = j2;
            }
            if !self.less(cmp, self.heap[j], self.heap[i]) {
                break;
            }
            self.heap.swap(i, j);
            i = j;
        }
        i > i0
    }
}

impl Drop for MergeSort {
    /// Go's `Cleanup`.
    fn drop(&mut self) {
        self.runs.clear();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Writes the values of `vec` to a new file at `path` as BSUP, in frames
/// of `chunk` values, each of which is a chunk read back: column frames,
/// or row frames if `rows`.
fn write_frames(path: &Path, vec: &Any, chunk: usize, rows: bool) -> Result<()> {
    let file = File::create(path).map_err(spill_err)?;
    let opts = WriterOpts {
        frame_cap: chunk as u64,
        rows,
    };
    let mut w = new_writer(BufWriter::new(file), opts);
    let n = vec.len();
    let mut off = 0;
    while off < n {
        let end = (off + chunk as u32).min(n);
        let index: Vec<u32> = (off..end).collect();
        w.push(&pick(vec, &index)).map_err(bsup_err)?;
        off = end;
    }
    let w = w.close().map_err(bsup_err)?;
    w.into_inner().map_err(|e| spill_err(e.into_error()))?;
    Ok(())
}

/// The next chunk of a run, or `None` at its end.
fn next_chunk(reader: &mut bsupio::Reader) -> Result<Option<Any>> {
    loop {
        match reader.pull(false)? {
            Some(vec) if vec.is_empty() => continue,
            res => return Ok(res),
        }
    }
}

/// About the bytes of memory of each value of `chunk`, which isn't empty.
fn row_bytes(chunk: &Any) -> usize {
    chunk.heap_size() / chunk.len() as usize
}

fn bsup_err(e: superdb::Error) -> Error {
    Error::new(format!("sort spill: {e}"))
}

fn spill_err(e: io::Error) -> Error {
    Error::new(format!("sort spill: {e}"))
}

/// Creates a new temporary directory (Go's `TempDir`, `os.MkdirTemp`).
fn temp_dir() -> Result<PathBuf> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let n = COUNT.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = base.join(format!("{TEMP_PREFIX}{}-{n}-{nanos}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(spill_err(e)),
        }
    }
}
