//! A reader of Parquet (Go's `parquetio.Reader`), which builds vectors
//! from the Arrow arrays arrow-rs decodes, a row group at a time.
//!
//! As in Go, the scan's projection picks the columns read, and a query
//! that needs no data (e.g., `count()`) gets null vectors of each row
//! group's length without reading any.  Row groups are decoded on up to
//! `concurrent_readers` threads and delivered in order (see
//! [`Pipeline`]).  Go's reader also skips row groups by their statistics
//! with the scan's meta filter, which isn't ported.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex};

use bytes::Bytes;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ParquetRecordBatchReaderBuilder};
use parquet::file::reader::{ChunkReader, Length};
use superdb::{Context, Type};
use superdb_vector::Any;
use superdb_vector::projection::Projection;

use crate::anyio::{Input, ReadSeek, Source};
use crate::arrowio::tovec::VecBuilder;
use crate::arrowio::types::{Mapping, Types};
use crate::{Error, VecReader};

/// Go's `ArrowReadProperties.BatchSize`.
const BATCH_SIZE: usize = 16184;

/// Go's `errNotSeekable`.
const NOT_SEEKABLE: &str = "Parquet format requires seekable input";

/// The bytes of a seekable input, shared by the threads that read it.
pub(crate) struct SeekSource {
    r: Mutex<Box<dyn ReadSeek>>,
    start: u64,
    len: u64,
}

impl SeekSource {
    pub(crate) fn new(mut r: Box<dyn ReadSeek>) -> io::Result<SeekSource> {
        let start = r.stream_position()?;
        let end = r.seek(SeekFrom::End(0))?;
        Ok(SeekSource {
            r: Mutex::new(r),
            start,
            len: end - start,
        })
    }

    fn read_at(&self, off: u64, b: &mut [u8]) -> io::Result<usize> {
        let mut r = self.r.lock().unwrap_or_else(|e| e.into_inner());
        r.seek(SeekFrom::Start(self.start + off))?;
        let mut n = 0;
        while n < b.len() {
            match r.read(&mut b[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    }
}

impl Length for SeekSource {
    fn len(&self) -> u64 {
        self.len
    }
}

/// A reader of a [`SeekSource`] from an offset.
pub(crate) struct OffsetReader {
    src: Arc<SeekSource>,
    off: u64,
}

impl Read for OffsetReader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.src.read_at(self.off, b)?;
        self.off += n as u64;
        Ok(n)
    }
}

/// A [`SeekSource`] that can be cloned for each reader of it.
#[derive(Clone)]
pub(crate) struct Shared(Arc<SeekSource>);

impl Length for Shared {
    fn len(&self) -> u64 {
        self.0.len
    }
}

impl ChunkReader for Shared {
    type T = BufReader<OffsetReader>;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        Ok(BufReader::with_capacity(
            64 * 1024,
            OffsetReader {
                src: self.0.clone(),
                off: start,
            },
        ))
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let mut b = vec![0u8; length];
        let n = self.0.read_at(start, &mut b)?;
        if n < length {
            return Err(parquet::errors::ParquetError::EOF(format!(
                "expected {length} bytes at offset {start}, found {n}"
            )));
        }
        Ok(b.into())
    }
}

fn parquet_error(e: parquet::errors::ParquetError) -> Error {
    Error::new(e.to_string())
}

/// What the reader reads of each row group.
struct Plan {
    source: Shared,
    meta: ArrowReaderMetadata,
    /// The leaf columns read, or `None` for all.
    mask: Option<ProjectionMask>,
    /// The order of the columns of the batches read, as Go's pqarrow gives
    /// them (in the order of the projection), if not the file's.
    order: Option<Vec<usize>>,
    /// Whether the query needs none of the data.
    empty: bool,
}

impl Plan {
    /// The vectors of row group `rg`.
    fn read_row_group(&self, sctx: &Context, rg: usize) -> Result<Vec<Any>, Error> {
        if self.empty {
            let n = self.meta.metadata().row_group(rg).num_rows();
            return Ok(vec![superdb_vector::Null::new(n as u32).into()]);
        }
        let mut b = ParquetRecordBatchReaderBuilder::new_with_metadata(
            self.source.clone(),
            self.meta.clone(),
        )
        .with_row_groups(vec![rg])
        .with_batch_size(BATCH_SIZE);
        if let Some(mask) = &self.mask {
            b = b.with_projection(mask.clone());
        }
        let reader = b.build().map_err(parquet_error)?;
        let builder = VecBuilder {
            sctx,
            mapping: Mapping::Parquet,
        };
        let mut typ: Option<Type> = None;
        let mut out = Vec::new();
        for batch in reader {
            let mut batch = batch.map_err(|e| Error::new(e.to_string()))?;
            if let Some(order) = &self.order {
                batch = batch
                    .project(order)
                    .map_err(|e| Error::new(e.to_string()))?;
            }
            if batch.num_rows() == 0 {
                continue;
            }
            if typ.is_none() {
                let types = Types {
                    sctx,
                    mapping: Mapping::Parquet,
                };
                typ = Some(types.record(batch.schema().fields())?);
            }
            out.push(builder.batch(&batch, typ.as_ref().unwrap())?);
        }
        Ok(out)
    }
}

/// A reader of a Parquet input, a vector per batch of a row group.
pub struct Reader {
    sctx: Context,
    plan: Arc<Plan>,
    num_row_groups: usize,
    next_row_group: usize,
    /// Vectors of the current row group not yet returned.
    ready: VecDeque<Any>,
    concurrent: usize,
    pipeline: Option<Pipeline>,
    failed: bool,
}

impl Reader {
    /// Go's `parquetio.NewReader`: a reader of `input`, which must be
    /// seekable, reading the data `projection` needs on up to `concurrent`
    /// threads.
    pub fn new(
        sctx: &Context,
        input: Input,
        projection: &Projection,
        concurrent: usize,
    ) -> Result<Reader, Error> {
        Reader::open(sctx, input, projection, concurrent).map_err(|(e, _)| e)
    }

    /// [`Reader::new`], returning the input, from its start, if it isn't
    /// Parquet (for format detection, which then tries other formats).
    pub fn open(
        sctx: &Context,
        input: Input,
        projection: &Projection,
        concurrent: usize,
    ) -> Result<Reader, (Error, Input)> {
        let r = match input.into_source() {
            Source::Seek(r) => r,
            Source::Stream(r) => return Err((Error::new(NOT_SEEKABLE), Input::from_reader(r))),
        };
        let src = match SeekSource::new(r) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                return Err((Error::from(e), Input::from_bytes(Vec::<u8>::new())));
            }
        };
        let source = Shared(src);
        let meta = match ArrowReaderMetadata::load(&source, Default::default()) {
            Ok(m) => m,
            Err(e) => {
                let Shared(src) = source;
                let s = Arc::try_unwrap(src).ok().expect("no other references");
                let mut r = s.r.into_inner().unwrap_or_else(|e| e.into_inner());
                let input = match r.seek(SeekFrom::Start(s.start)) {
                    Ok(_) => Input::from_seekable(r),
                    Err(_) => Input::from_bytes(Vec::<u8>::new()),
                };
                return Err((parquet_error(e), input));
            }
        };
        // Type-only projections aren't supported, so the data for those
        // paths is read.
        let proj = projection.no_types();
        let empty = proj.is_empty();
        let (mask, order) = column_mask(&meta, &proj.paths());
        let num_row_groups = meta.metadata().num_row_groups();
        Ok(Reader {
            sctx: sctx.clone(),
            plan: Arc::new(Plan {
                source,
                meta,
                mask,
                order,
                empty,
            }),
            num_row_groups,
            next_row_group: 0,
            ready: VecDeque::new(),
            concurrent: concurrent.max(1),
            pipeline: None,
            failed: false,
        })
    }

    /// Go's `Reader.Type`: the type of the file's records.  Decimals have
    /// the reader's float64 type; other types are those of the Arrow
    /// reader (as Go's `arrowio.NewTypeFromSchema` gives them).
    pub fn typ(&self) -> Result<Type, Error> {
        let types = Types {
            sctx: &self.sctx,
            mapping: Mapping::ParquetSchema,
        };
        types.record(self.plan.meta.schema().fields())
    }
}

/// Go's `columnIndexes` and pqarrow's `GetFieldIndices`: the leaf columns
/// under `paths`, and the order of the top-level fields they belong to,
/// first by first occurrence.  No match reads every column, as in Go.
fn column_mask(
    meta: &ArrowReaderMetadata,
    paths: &[Vec<String>],
) -> (Option<ProjectionMask>, Option<Vec<usize>>) {
    let descr = meta.metadata().file_metadata().schema_descr();
    let mut leaves = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    for path in paths {
        for i in 0..descr.num_columns() {
            let col = descr.column(i);
            let parts = col.path().parts();
            if parts.len() >= path.len() && parts[..path.len()] == path[..] {
                if !leaves.contains(&i) {
                    leaves.push(i);
                }
                let root = descr.get_column_root_idx(i);
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
        }
    }
    if leaves.is_empty() {
        return (None, None);
    }
    let mask = ProjectionMask::leaves(descr, leaves);
    // The batches hold the roots in the file's order.
    let mut sorted = roots.clone();
    sorted.sort();
    let order: Vec<usize> = roots
        .iter()
        .map(|r| sorted.iter().position(|s| s == r).unwrap())
        .collect();
    let identity = order.iter().enumerate().all(|(i, &o)| i == o);
    (Some(mask), (!identity).then_some(order))
}

impl VecReader for Reader {
    fn read_vec(&mut self) -> Result<Option<Any>, Error> {
        loop {
            if let Some(v) = self.ready.pop_front() {
                return Ok(Some(v));
            }
            if self.failed {
                return Ok(None);
            }
            let next = if self.concurrent > 1 && self.num_row_groups > 1 {
                if self.pipeline.is_none() {
                    self.pipeline = Some(Pipeline::start(
                        &self.sctx,
                        self.plan.clone(),
                        self.num_row_groups,
                        self.concurrent,
                    ));
                }
                self.pipeline.as_mut().unwrap().next()
            } else if self.next_row_group < self.num_row_groups {
                let rg = self.next_row_group;
                self.next_row_group += 1;
                Some(self.plan.read_row_group(&self.sctx, rg))
            } else {
                None
            };
            match next {
                None => return Ok(None),
                Some(Ok(vecs)) => self
                    .ready
                    .extend(vecs.into_iter().filter(|v| !v.is_empty())),
                Some(Err(e)) => {
                    self.failed = true;
                    return Err(e);
                }
            }
        }
    }

    fn schema_type(&self) -> Option<Type> {
        self.typ().ok()
    }
}

/// Row groups decoded on several threads and delivered in order.  The
/// threads take the next row group in turn, so no more than one per
/// thread, plus the one being delivered, is in memory.
struct Pipeline {
    shared: Arc<(Mutex<State>, Condvar)>,
    threads: Vec<std::thread::JoinHandle<()>>,
    next: usize,
    num_row_groups: usize,
}

struct State {
    /// The next row group a thread takes.
    take: usize,
    /// Row groups decoded and not yet delivered.
    done: BTreeMap<usize, Result<Vec<Any>, Error>>,
    /// The next row group delivered.
    deliver: usize,
    stopped: bool,
}

impl Pipeline {
    fn start(sctx: &Context, plan: Arc<Plan>, num_row_groups: usize, n: usize) -> Pipeline {
        let shared = Arc::new((
            Mutex::new(State {
                take: 0,
                done: BTreeMap::new(),
                deliver: 0,
                stopped: false,
            }),
            Condvar::new(),
        ));
        let n = n.min(num_row_groups);
        let threads = (0..n)
            .map(|_| {
                let shared = shared.clone();
                let plan = plan.clone();
                let sctx = sctx.clone();
                std::thread::spawn(move || worker(&sctx, &plan, &shared, num_row_groups, n))
            })
            .collect();
        Pipeline {
            shared,
            threads,
            next: 0,
            num_row_groups,
        }
    }

    fn next(&mut self) -> Option<Result<Vec<Any>, Error>> {
        if self.next >= self.num_row_groups {
            return None;
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(r) = st.done.remove(&self.next) {
                self.next += 1;
                st.deliver = self.next;
                cv.notify_all();
                return Some(r);
            }
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn worker(
    sctx: &Context,
    plan: &Plan,
    shared: &(Mutex<State>, Condvar),
    num_row_groups: usize,
    n: usize,
) {
    let (lock, cv) = shared;
    loop {
        let rg = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            // Read ahead no more than a row group per thread.
            while !st.stopped && st.take < num_row_groups && st.take >= st.deliver + n {
                st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.stopped || st.take >= num_row_groups {
                return;
            }
            st.take += 1;
            st.take - 1
        };
        let r = plan.read_row_group(sctx, rg);
        let failed = r.is_err();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.done.insert(rg, r);
        if failed {
            // Row groups after a failed one aren't read.
            st.stopped = true;
        }
        cv.notify_all();
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
            cv.notify_all();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{ArrayRef, RecordBatch, StringArray};
    use arrow_schema::{Field, Schema};
    use parquet::arrow::ArrowWriter;
    use superdb::Context;
    use superdb_vector::projection::Projection;

    use super::Reader;
    use crate::anyio::Input;
    use crate::{Reader as _, VecValues};

    /// pqarrow reads a column of Parquet's JSON logical type as binary,
    /// where arrow-rs reads it as strings, so it's bytes, as in Go.
    #[test]
    fn json_is_bytes() {
        let field = Field::new("j", arrow_schema::DataType::Utf8, false)
            .with_extension_type(arrow_schema::extension::Json::default());
        let schema = Arc::new(Schema::new(vec![field]));
        let col: ArrayRef = Arc::new(StringArray::from(vec!["{\"a\":1}"]));
        let batch = RecordBatch::try_new(schema.clone(), vec![col]).unwrap();
        let mut file = Vec::new();
        let mut w = ArrowWriter::try_new(&mut file, schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let sctx = Context::new();
        let r = Reader::new(&sctx, Input::from_bytes(file), &Projection::default(), 1).unwrap();
        assert_eq!(superdb::sup::format_type(&r.typ().unwrap()), "{j:bytes}");
        let mut vals = VecValues::new(r);
        let v = vals.read().unwrap().unwrap();
        assert_eq!(superdb::sup::format_value(&v), "{j:0x7b2261223a317d}");
    }
}
