//! Reading BSUP as vectors (Go's `sio/bsupio/reader.go`).
//!
//! Column frames are loaded straight into vectors by the BSUP vector
//! loader ([`superdb_vector::loader`]) with the scan's projection, so only
//! the data the query needs is read and decoded.  Row frames are built
//! into vectors from the bodies of their values.  A seekable input (a file
//! or bytes in memory) is read by random access ([`Seekable`]), and any
//! other a frame at a time ([`Stream`]).
//!
//! The scan's data filter is applied here, as in Go: the compiler drops
//! the `where` that it pushes down into a scan of BSUP files, so the
//! reader must apply it.
//!
//! Frames are decoded on several threads, as Go's reader decodes them on
//! the goroutines of the scan's concurrent pullers (see
//! [`Pushdown::concurrent_readers`]).  Go hands each puller the next
//! frame, so a parallelized query sees its frames in any order; Rust's
//! `super` queries aren't parallelized, so this reader decodes frames
//! concurrently but returns their vectors in order, and every query gets
//! the parallelism, not only those Go's optimizer parallelizes.  Table
//! scans read each object on one thread, as Go's do.  Each
//! frame's typedefs are its own (Go's `RowFrame.Deserialize` says so), so
//! frames decode independently into the query's type context, which is
//! safe to share between threads.
//!
//! Go's reader also takes the scan's search filter, which skips column
//! frames with no match before the data filter runs, and loads unordered
//! frames a vector at a time.  Those are optimizations not ported yet.

use std::collections::{BTreeSet, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use superdb::bsup::{Frame, FrameIter, Seekable, Stream};
use superdb_sio::anyio::{Input, Source};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::Projection;
use superdb_vector::{Any, DynamicValueBuilder, Null, pick, unbuildable};

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::op::filter::bool_mask;
use crate::vio::Puller;

/// What a scan needs of its inputs (the part of Go's `vio.Pushdown` that
/// the BSUP reader uses), and how many threads read them.  Other formats
/// read all of their data and leave filtering to the query.
#[derive(Clone, Default)]
pub struct Pushdown {
    /// The data the query needs.
    pub projection: Projection,
    /// The filter the compiler pushed into the scan, if any.
    pub data_filter: Option<DataFilter>,
    /// The number of threads that decode the frames of a BSUP input (Go's
    /// `concurrentReaders`, which Go passes beside its pushdown).  Zero
    /// and one decode them on the puller's thread.
    pub concurrent_readers: usize,
}

/// A filter the compiler pushed into a scan (Go's `vio.Filter`).
#[derive(Clone)]
pub struct DataFilter {
    /// The data the filter needs.
    pub projection: Projection,
    /// Instances of the predicate, shared by the readers of the scan's
    /// inputs and their threads.  Evaluators may keep state, so each
    /// evaluation takes one of its own (Go compiles a filter for each
    /// concurrent puller).
    exprs: Arc<EvalPool>,
}

/// Evaluators of one expression, lent out one evaluation at a time.
struct EvalPool {
    free: Mutex<Vec<BoxEval>>,
    returned: Condvar,
}

/// An evaluator borrowed from an [`EvalPool`], given back when dropped
/// (even by a panic, so other threads don't wait for it forever).
struct Lent<'a> {
    pool: &'a EvalPool,
    eval: Option<BoxEval>,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if let Some(e) = self.eval.take() {
            lock(&self.pool.free).push(e);
            self.pool.returned.notify_one();
        }
    }
}

/// Locks `m`, whose data stays usable if a thread panicked holding it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl DataFilter {
    /// A filter of the data in `projection` by `exprs`, instances of one
    /// predicate: as many as the threads that may evaluate it at once
    /// (more threads wait their turn).
    ///
    /// # Panics
    ///
    /// If `exprs` is empty.
    pub fn new(projection: Projection, exprs: Vec<BoxEval>) -> DataFilter {
        assert!(!exprs.is_empty(), "a data filter needs an evaluator");
        DataFilter {
            projection,
            exprs: Arc::new(EvalPool {
                free: Mutex::new(exprs),
                returned: Condvar::new(),
            }),
        }
    }

    /// Go's `evalDataFilter`: `None` if no value of `vec` passes the filter,
    /// or the slots of the values that pass, empty if they all do.
    fn eval(&self, vec: &Any) -> Option<Vec<u32>> {
        let pool = &*self.exprs;
        let mut lent = {
            let mut free = lock(&pool.free);
            loop {
                if let Some(e) = free.pop() {
                    break Lent {
                        pool,
                        eval: Some(e),
                    };
                }
                free = pool.returned.wait(free).unwrap_or_else(|e| e.into_inner());
            }
        };
        let mask = lent.eval.as_mut().expect("lent").eval(vec);
        drop(lent);
        let index = bool_mask(&mask);
        if index.is_empty() {
            None
        } else if index.len() == vec.len() as usize {
            Some(Vec::new())
        } else {
            Some(index)
        }
    }
}

/// The runtime's error for an error reading BSUP.
fn bsup_error(e: superdb::Error) -> Error {
    match e {
        superdb::Error::Unsupported(what) => unsupported_error(&what),
        e => Error::new(e.to_string()),
    }
}

/// A puller of the values of a BSUP input, a frame at a time (Go's
/// `bsupio.NewReader`).
pub struct Reader {
    rctx: Arc<Context>,
    state: State,
}

enum State {
    /// Frames read and decoded on the puller's thread.
    Serial(Box<dyn FrameIter>, Decoder),
    /// Frames decoded on threads of their own.
    Concurrent(Concurrent),
    /// The frames have ended, failed, or been abandoned.
    Done,
}

impl Reader {
    /// A reader of `input` for a scan with `pushdown`.
    pub fn new(rctx: &Arc<Context>, input: Input, pushdown: Pushdown) -> Result<Reader> {
        let frames: Box<dyn FrameIter> = match input.into_source() {
            Source::Seek(r) => Box::new(Seekable::new(
                crate::exec::read_at(r).map_err(|e| Error::new(e.to_string()))?,
            )),
            Source::Stream(r) => Box::new(Stream::new(r)),
        };
        Ok(Reader::from_frames(rctx, frames, pushdown))
    }

    /// A reader of the frames of `frames` for a scan with `pushdown` (e.g.,
    /// of a table's data object, or of some of its frames), with
    /// `pushdown.concurrent_readers` threads decoding them.
    pub fn from_frames(
        rctx: &Arc<Context>,
        frames: Box<dyn FrameIter>,
        pushdown: Pushdown,
    ) -> Reader {
        Reader::with_budget(rctx, frames, pushdown, DEFAULT_BUDGET)
    }

    /// [`Reader::from_frames`] with a concurrent reader's frames bounded
    /// by `budget` bytes (see [`DEFAULT_BUDGET`]).
    fn with_budget(
        rctx: &Arc<Context>,
        frames: Box<dyn FrameIter>,
        pushdown: Pushdown,
        budget: u64,
    ) -> Reader {
        let readers = pushdown.concurrent_readers;
        let decoder = Decoder::new(rctx, pushdown);
        let state = if readers > 1 {
            State::Concurrent(Concurrent::new(frames, decoder, readers, budget))
        } else {
            State::Serial(frames, decoder)
        };
        Reader {
            rctx: rctx.clone(),
            state,
        }
    }

    fn next(&mut self) -> Result<Option<Any>> {
        match &mut self.state {
            State::Serial(frames, decoder) => loop {
                self.rctx.err()?;
                let Some(frame) = frames.next_frame().map_err(bsup_error)? else {
                    return Ok(None);
                };
                if let Some(vec) = decoder.decode(frame)? {
                    return Ok(Some(vec));
                }
            },
            State::Concurrent(c) => c.next(&self.rctx),
            State::Done => Ok(None),
        }
    }
}

impl Puller for Reader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            // Dropping a concurrent reader stops and joins its threads.
            self.state = State::Done;
            return Ok(None);
        }
        let out = self.next();
        if !matches!(out, Ok(Some(_))) {
            self.state = State::Done;
        }
        out
    }
}

/// Decodes frames into the vectors a query needs: the part of a reader
/// that its threads share.
struct Decoder {
    rctx: Arc<Context>,
    pushdown: Pushdown,
    /// Go's `dfProjContainsProj`: whether the data the filter loads is
    /// all the data the query needs.
    filter_loads_all: bool,
}

impl Decoder {
    fn new(rctx: &Arc<Context>, pushdown: Pushdown) -> Decoder {
        let filter_loads_all = pushdown.data_filter.as_ref().is_some_and(|df| {
            !df.projection.has_types_anywhere() && df.projection.contains(&pushdown.projection)
        });
        Decoder {
            rctx: rctx.clone(),
            pushdown,
            filter_loads_all,
        }
    }

    /// The vector of the values of `frame` the query needs, or `None` if
    /// there are none (a control frame, or no value passes the filter).
    fn decode(&self, frame: Frame) -> Result<Option<Any>> {
        let sctx = &self.rctx.sctx;
        let vec = match frame {
            Frame::Column(f) => {
                let loader = FrameLoader::new(sctx, f).map_err(bsup_error)?;
                match self.load_and_filter(&loader).map_err(bsup_error)? {
                    Some(vec) => vec,
                    None => return Ok(None),
                }
            }
            // Control messages are for readers of query results.
            Frame::Row(f) if f.is_control() => return Ok(None),
            Frame::Row(f) => {
                // Go's `RowFrame.Deserialize`: each value's body goes
                // straight into the builder, without making a value.
                let mut b = DynamicValueBuilder::new();
                // The last type checked by unbuildable, as runs
                // of values of one type are common.
                let mut checked: Option<superdb::Type> = None;
                f.read_values(sctx, |ty, body| -> superdb::Result<()> {
                    superdb::Value::check(sctx, ty, body)?;
                    if checked.as_ref() != Some(ty) {
                        if let Some(m) = unbuildable(ty) {
                            return Err(superdb::Error::Message(format!(
                                "bsup: can't read values of type {ty}: \
                                 no vector holds {m} there"
                            )));
                        }
                        checked = Some(ty.clone());
                    }
                    b.write(ty, body);
                    Ok(())
                })
                .map_err(bsup_error)?;
                match self.filter(b.build(sctx)) {
                    Some(vec) => vec,
                    None => return Ok(None),
                }
            }
        };
        Ok(if vec.is_empty() { None } else { Some(vec) })
    }

    /// The values of `vec` that pass the data filter, or `None` if none do
    /// (Go's handling of a row frame).
    fn filter(&self, vec: Any) -> Option<Any> {
        match &self.pushdown.data_filter {
            None => Some(vec),
            Some(df) => match df.eval(&vec)? {
                index if index.is_empty() => Some(vec),
                index => Some(pick(&vec, &index)),
            },
        }
    }

    /// Go's `loadAndFilter`: the data the query needs of the values of a
    /// column frame that pass the data filter, or `None` if none do.
    fn load_and_filter(&self, loader: &FrameLoader) -> superdb::Result<Option<Any>> {
        let load = |p: &Projection| -> superdb::Result<Any> {
            if p.is_empty() {
                // No data is needed, only the number of values.
                Ok(Null::new(loader.len()).into())
            } else {
                loader.load(p)
            }
        };
        let mut filtered = None;
        let mut index = Vec::new();
        if let Some(df) = &self.pushdown.data_filter {
            let vec = load(&df.projection)?;
            match df.eval(&vec) {
                Some(i) => index = i,
                None => return Ok(None),
            }
            filtered = Some(vec);
        }
        let projection = &self.pushdown.projection;
        if projection.is_empty() && !index.is_empty() {
            // A new vector is cheaper than a pick.
            return Ok(Some(Null::new(index.len() as u32).into()));
        }
        let vec = match filtered {
            Some(vec) if projection.is_empty() || self.filter_loads_all => vec,
            _ => load(projection)?,
        };
        if index.is_empty() {
            Ok(Some(vec))
        } else {
            Ok(Some(pick(&vec, &index)))
        }
    }
}

/// The outcome of decoding a frame: its vector, if any, an error, or the
/// panic of the thread that decoded it, which the puller resumes.
type Outcome = std::thread::Result<Result<Option<Any>>>;

/// The bytes of memory that the frames a concurrent reader has read ahead
/// of the puller may take, by default: the frames being decoded and the
/// vectors decoded and not yet taken.  A frame the puller needs next is
/// read whatever its size, so a frame larger than this is read on its
/// own.  (Go bounds its frames by number: a channel of GOMAXPROCS frames
/// and a frame per reader.  Its peak memory reading large frames comes to
/// about as many decoded frames as readers.)
pub const DEFAULT_BUDGET: u64 = 256 << 20;

/// Frames decoded on up to `readers` threads and returned in order (the
/// concurrency of Go's dispatcher and its readers).
///
/// The threads take turns reading the next frame from the frame iterator
/// (cheap for a seekable input, whose frames' bodies are read when
/// they're decoded), then decode it on their own.
///
/// Threads start as the puller needs them: while the puller waits for a
/// frame and every thread is busy, another starts, up to `readers`.
/// A query that consumes its vectors faster than the threads decode them
/// gets more threads; one that consumes them more slowly, or a small
/// input, starts few.
///
/// The frames read and not yet taken are bounded twice.  By number: one
/// more than the threads started, so each thread has about one frame
/// ahead of the puller, as each of Go's readers has the frame it decoded
/// until its puller takes it.  And by memory: no frame is read while the
/// frames read and not yet taken take `budget` bytes or more (see
/// [`Frames::charged`]).  The threads stay until the reader
/// stops (done, the end, an error, or dropping the reader), which stops
/// them and joins them; a thread decoding a frame finishes that frame
/// first.
///
/// The first error in frame order is returned after the frames before it,
/// and no frame is read after a frame fails (though frames after it may
/// have been read already).
struct Concurrent {
    shared: Arc<Shared>,
}

struct Shared {
    decoder: Decoder,
    readers: usize,
    budget: u64,
    state: Mutex<Frames>,
    /// Signaled when a frame's outcome is ready or the frames end (the
    /// puller waits on it).
    ready: Condvar,
    /// Signaled when a thread may read the next frame or should stop.
    room: Condvar,
    /// Signaled when a frame's decoding finishes or the reader stops, if a
    /// decoding waits for its turn (see [`Shared::decode_in_order`]).
    turn: Condvar,
}

/// The state of a [`Concurrent`] reader.
struct Frames {
    /// The frame iterator, which a thread takes while it reads a frame, and
    /// which is dropped at the end.
    iter: Option<Box<dyn FrameIter>>,
    /// Whether a thread is reading a frame.
    reading: bool,
    /// The number of the next frame to read.
    next: u64,
    /// The number of the frame at which reading stops: the number of
    /// frames, once the iterator ends, one past the first frame that
    /// fails, or the next frame when the query is canceled.
    end: u64,
    /// The number of the next frame the puller takes.
    taken: u64,
    /// The outcomes of frames decoded and not yet taken, by number, with
    /// the bytes charged for each.
    outcomes: HashMap<u64, (Outcome, u64)>,
    /// The bytes charged for the frames read and not yet taken: for a
    /// frame being decoded, its size and an estimate of its vector's; for
    /// a decoded frame, its vector's size ([`Any::heap_size`]).
    charged: u64,
    /// The sizes of the frames decoded so far and of their vectors, whose
    /// ratio estimates the size of a frame's vector before it's decoded.
    frame_bytes: u64,
    vector_bytes: u64,
    /// The most bytes charged at once, and the most for one frame (for
    /// tests).
    #[cfg_attr(not(test), allow(dead_code))]
    peak: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    largest: u64,
    /// The frames being decoded, and the number of decodings finished (see
    /// [`Shared::decode_in_order`]), and the number waiting their turn.
    decoding: BTreeSet<u64>,
    decoded: u64,
    deferred: usize,
    /// Whether the reader has been stopped.
    stopped: bool,
    /// Whether the puller is waiting for a frame.
    waiting: bool,
    /// The threads started and the number of them not decoding a frame.
    threads: Vec<JoinHandle<()>>,
    idle: usize,
}

impl Frames {
    /// The bytes to charge for a frame of `size` bytes while it's decoded.
    fn estimate(&self, size: u64) -> u64 {
        let vector = if self.frame_bytes == 0 {
            size
        } else {
            (size as f64 * self.vector_bytes as f64 / self.frame_bytes as f64) as u64
        };
        size.saturating_add(vector)
    }
}

/// The size of `frame` in its input.
fn frame_size(frame: &Frame) -> u64 {
    match frame {
        Frame::Column(f) => f.size(),
        Frame::Row(f) => f.size(),
    }
}

impl Concurrent {
    fn new(iter: Box<dyn FrameIter>, decoder: Decoder, readers: usize, budget: u64) -> Concurrent {
        Concurrent {
            shared: Arc::new(Shared {
                decoder,
                readers,
                budget,
                state: Mutex::new(Frames {
                    iter: Some(iter),
                    reading: false,
                    next: 0,
                    end: u64::MAX,
                    taken: 0,
                    outcomes: HashMap::new(),
                    charged: 0,
                    frame_bytes: 0,
                    vector_bytes: 0,
                    peak: 0,
                    largest: 0,
                    decoding: BTreeSet::new(),
                    decoded: 0,
                    deferred: 0,
                    stopped: false,
                    waiting: false,
                    threads: Vec::new(),
                    idle: 0,
                }),
                ready: Condvar::new(),
                room: Condvar::new(),
                turn: Condvar::new(),
            }),
        }
    }

    /// The vector of the next frame that has one, in frame order.
    fn next(&mut self, rctx: &Context) -> Result<Option<Any>> {
        let shared = &self.shared;
        let mut st = shared.lock();
        loop {
            rctx.err()?;
            let taken = st.taken;
            if let Some((outcome, charge)) = st.outcomes.remove(&taken) {
                st.taken += 1;
                st.charged -= charge;
                shared.room.notify_one();
                match outcome {
                    Err(panic) => {
                        drop(st);
                        resume_unwind(panic)
                    }
                    Ok(Ok(None)) => continue,
                    Ok(out) => return out,
                }
            }
            if st.taken >= st.end {
                return Ok(None);
            }
            // The frame isn't ready.
            if let Err(e) = shared.grow(&mut st)
                && st.threads.is_empty()
            {
                return Err(Error::new(format!("bsup: can't start a reader: {e}")));
            }
            st.waiting = true;
            st = shared.ready.wait(st).unwrap_or_else(|e| e.into_inner());
            st.waiting = false;
        }
    }
}

impl Drop for Concurrent {
    /// Stops the threads and waits for them to end.
    fn drop(&mut self) {
        let threads = {
            let mut st = self.shared.lock();
            st.stopped = true;
            st.iter = None;
            st.outcomes.clear();
            std::mem::take(&mut st.threads)
        };
        self.shared.room.notify_all();
        self.shared.turn.notify_all();
        for t in threads {
            // A thread's panic is in the outcome of its frame, so it isn't
            // lost unless the puller stopped before that frame.
            let _ = t.join();
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Frames> {
        lock(&self.state)
    }

    /// Whether a thread may read the next frame now.  When no frame is
    /// read and not taken, nothing is charged, so the frame the puller
    /// needs is read whatever its size.
    fn may_read(&self, st: &Frames) -> bool {
        !st.reading
            && st.next < st.end
            && st.next < st.taken + st.threads.len() as u64 + 1
            && st.charged < self.budget
    }

    /// Starts another thread if every thread is busy and another could
    /// read a frame now.  The puller calls it when it waits for a frame,
    /// and a thread when it has read a frame while the puller waits, so
    /// the threads grow while they don't keep up with the puller.
    fn grow(self: &Arc<Shared>, st: &mut Frames) -> std::io::Result<()> {
        if st.idle == 0 && st.threads.len() < self.readers && self.may_read(st) {
            self.start(st)?;
        }
        Ok(())
    }

    /// Starts a thread decoding frames.
    fn start(self: &Arc<Shared>, st: &mut Frames) -> std::io::Result<()> {
        let shared = self.clone();
        let t = std::thread::Builder::new()
            .name("bsup reader".into())
            .spawn(move || shared.work())?;
        st.threads.push(t);
        st.idle += 1;
        Ok(())
    }

    /// The loop of a thread: read a frame, decode it, and leave its
    /// outcome for the puller, until the frames end or the reader stops.
    fn work(self: Arc<Shared>) {
        let mut st = self.lock();
        loop {
            // Wait for a frame to read.
            loop {
                // A thread stays until the reader stops, even after the
                // frames end: when a thread ends, the allocator abandons
                // the memory it allocated, which makes freeing the
                // vectors it decoded, after it ends, slower.
                if st.stopped {
                    st.idle -= 1;
                    return;
                }
                if self.may_read(&st) {
                    break;
                }
                st = self.room.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if self.decoder.rctx.err().is_err() {
                // The puller returns the error.
                st.end = st.next;
                self.ready.notify_one();
                continue;
            }
            let n = st.next;
            let mut iter = st.iter.take().expect("frames left to read");
            st.reading = true;
            drop(st);
            let read = catch_unwind(AssertUnwindSafe(|| iter.next_frame()));
            st = self.lock();
            st.reading = false;
            if st.stopped {
                continue;
            }
            let frame = match read {
                Ok(Ok(Some(frame))) => frame,
                Ok(Ok(None)) => {
                    st.end = st.end.min(n);
                    self.ready.notify_one();
                    continue;
                }
                Ok(Err(e)) => {
                    st.outcomes.insert(n, (Ok(Err(bsup_error(e))), 0));
                    st.next = n + 1;
                    st.end = st.end.min(n + 1);
                    self.ready.notify_one();
                    continue;
                }
                Err(panic) => {
                    st.outcomes.insert(n, (Err(panic), 0));
                    st.next = n + 1;
                    st.end = st.end.min(n + 1);
                    self.ready.notify_one();
                    continue;
                }
            };
            let size = frame_size(&frame);
            let estimate = st.estimate(size);
            st.charged += estimate;
            st.peak = st.peak.max(st.charged);
            st.largest = st.largest.max(estimate);
            st.iter = Some(iter);
            st.next += 1;
            st.idle -= 1;
            st.decoding.insert(n);
            // Another thread may read the next frame while this one
            // decodes, or start, if the puller waits for a frame after its
            // second.  Until then, its pace doesn't show: a query often
            // takes its first vector into a buffer (e.g., a writer's frame)
            // and asks for the next at once, however slowly it consumes
            // them.  If no thread starts here, one starts when the puller
            // waits next.
            self.room.notify_one();
            if st.waiting && st.taken > 1 {
                let _ = self.grow(&mut st);
            }
            drop(st);
            let outcome = self.decode_in_order(n, frame);
            let charge = match &outcome {
                Some(Ok(Ok(Some(vec)))) => vec.heap_size() as u64,
                _ => 0,
            };
            st = self.lock();
            st.idle += 1;
            st.decoding.remove(&n);
            st.decoded += 1;
            st.charged = st.charged - estimate + charge;
            st.peak = st.peak.max(st.charged);
            st.largest = st.largest.max(charge);
            st.frame_bytes += size;
            st.vector_bytes += charge;
            if st.deferred > 0 {
                self.turn.notify_all();
            }
            let Some(outcome) = outcome else {
                continue;
            };
            if st.stopped {
                continue;
            }
            if !matches!(outcome, Ok(Ok(_))) {
                // No frame after the first that fails is read.
                st.end = st.end.min(n + 1);
            }
            st.outcomes.insert(n, (outcome, charge));
            self.ready.notify_one();
        }
    }
}

impl Shared {
    /// Decodes frame `n`, binding the new names of named types in frame
    /// order, as reading the frames one at a time would: if the frame
    /// would bind a name while an earlier frame is still being decoded
    /// (which might bind it differently), the decoding is abandoned before
    /// anything is bound, and the frame is decoded again once an earlier
    /// frame has finished, or none is left.  Only the frames that bind new
    /// names wait; the rest decode at once.  `None` if the reader stops
    /// meanwhile.
    fn decode_in_order(self: &Arc<Shared>, n: u64, frame: Frame) -> Option<Outcome> {
        loop {
            let decoded = self.lock().decoded;
            let deferred = std::rc::Rc::new(std::cell::Cell::new(false));
            let check: superdb::DeclareCheck = {
                let (shared, deferred) = (self.clone(), deferred.clone());
                std::rc::Rc::new(move || {
                    // Once refused, a decoding is refused every name: it
                    // went on without the refused name (the loader leaves
                    // out a name it can't bind), so it mustn't bind others.
                    if !deferred.get() && shared.lock().decoding.first() == Some(&n) {
                        return Ok(());
                    }
                    deferred.set(true);
                    Err(superdb::Error::Message(
                        "bsup: named type bound out of frame order".into(),
                    ))
                })
            };
            let frame = frame.clone();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                superdb::with_declare_check(&self.decoder.rctx.sctx, check, || {
                    self.decoder.decode(frame)
                })
            }));
            if !deferred.get() {
                return Some(outcome);
            }
            let mut st = self.lock();
            st.deferred += 1;
            while !st.stopped && st.decoded == decoded && st.decoding.first() != Some(&n) {
                st = self.turn.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.deferred -= 1;
            if st.stopped {
                return None;
            }
        }
    }
}

#[cfg(test)]
impl Reader {
    /// The state a concurrent reader's threads share, which each of them
    /// holds: once it's gone, they have all ended.
    fn threads(&self) -> Option<std::sync::Weak<Shared>> {
        match &self.state {
            State::Concurrent(c) => Some(Arc::downgrade(&c.shared)),
            _ => None,
        }
    }

    /// The state a concurrent reader's threads share.
    fn shared(&self) -> Option<Arc<Shared>> {
        match &self.state {
            State::Concurrent(c) => Some(c.shared.clone()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    //! Row frames read as vectors from the bodies of their values give the
    //! vectors that decoding the values, as the reader did before, gives.

    use super::*;
    use superdb::bsup::WriterOptions;
    use superdb_vector::to_values;

    const CORPUS: &str = include_str!("../../superdb-sio/tests/data/output_corpus.sup");

    /// Values beyond the corpus's: deeper nesting, unions of complex types,
    /// errors and named types inside containers, and type values of named
    /// types.
    const MORE: &str = r#"
type id=int64
{a:[error({x:1::id})],b:map{1::id:[set[2::id]]}}
[1::(int64|[string]|{a:id}),["x"]::(int64|[string]|{a:id}),{a:2::id}::(int64|[string]|{a:id})]
{t:<id>,ts:[<{x:id}>,<(int64|string)>]}
error([1,"a"])
type eid=error(id)
{e:error(1::id)::eid}
{u:null::(int64|string|null),o:{p?:none::id},o2:{p?:3::id}}
"#;

    fn parse(sctx: &superdb::Context, text: &str) -> Vec<superdb::Value> {
        let mut r = superdb::sup::Reader::new(sctx, text.as_bytes());
        let mut vals = Vec::new();
        while let Some(v) = r.read().expect("parses") {
            vals.push(v);
        }
        vals
    }

    /// The values as a BSUP file of row frames of `frame` values each,
    /// with a control frame after the first `control` values.
    fn rows(vals: &[superdb::Value], frame: usize, control: usize) -> Vec<u8> {
        let mut w = superdb::bsup::Writer::with_options(
            Vec::new(),
            WriterOptions {
                frame_values: frame,
                ..WriterOptions::default()
            },
        );
        for (i, v) in vals.iter().enumerate() {
            if i == control {
                w.write_control(&superdb::Value::String("ctl".into()))
                    .unwrap();
            }
            w.write_value(v).unwrap();
        }
        w.finish().unwrap()
    }

    /// The vectors of the row frames of `bytes` built as the reader did
    /// before: each value decoded, then written to the builder.
    fn by_values(sctx: &superdb::Context, bytes: &[u8]) -> superdb::Result<Vec<Any>> {
        let mut s = Seekable::new(Arc::new(bytes.to_vec()));
        let mut out = Vec::new();
        while let Some(frame) = s.next_frame()? {
            if let Frame::Row(f) = frame {
                if f.is_control() {
                    continue;
                }
                let mut b = DynamicValueBuilder::new();
                for v in &f.values(sctx)? {
                    b.write_value(sctx, v);
                }
                let vec = b.build(sctx);
                if !vec.is_empty() {
                    out.push(vec);
                }
            }
        }
        Ok(out)
    }

    /// The vectors the reader gives of `bytes`.
    fn by_reader(rctx: &Arc<Context>, bytes: &[u8]) -> Result<Vec<Any>> {
        let frames = Box::new(Seekable::new(Arc::new(bytes.to_vec())));
        let mut r = Reader::from_frames(rctx, frames, Pushdown::default());
        let mut out = Vec::new();
        while let Some(vec) = r.pull(false)? {
            out.push(vec);
        }
        Ok(out)
    }

    /// The values of `vec` with their types (Debug shows them).
    fn show(vec: &Any) -> Vec<String> {
        to_values(vec)
            .unwrap()
            .iter()
            .map(|v| format!("{v:?}"))
            .collect()
    }

    #[test]
    fn same_as_values() {
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        // One context read into by both paths, as a query's scan reads
        // all its files into one; each frame has its own typedefs.
        let rctx = Context::new(superdb::Context::new());
        let old = superdb::Context::new();
        let mut n = 0;
        for frame in [1, 2, 3, 7, 1000] {
            for control in [0, 5, vals.len()] {
                let bytes = rows(&vals, frame, control);
                let want = by_values(&old, &bytes).unwrap();
                let got = by_reader(&rctx, &bytes).unwrap();
                assert_eq!(want.len(), got.len(), "frame {frame}");
                for (w, g) in want.iter().zip(&got) {
                    // The same vector shape and types, not only values.
                    assert_eq!(w.kind(), g.kind(), "frame {frame}");
                    assert_eq!(show(w), show(g), "frame {frame}");
                }
                n += got.iter().map(|v| v.len() as usize).sum::<usize>();
            }
        }
        assert_eq!(n, vals.len() * 15);
    }

    #[test]
    fn malformed_bodies_fail() {
        // Bodies that don't decode are errors, as they were, and don't
        // reach the vector builder (whose builders panic on them).  Each
        // case changes a byte of a body found by the marker after it.
        let src = superdb::Context::new();
        // (value, marker, offset of the byte from the marker, its new value)
        let cases: &[(&str, isize, u8)] = &[
            // Invalid UTF-8 in a string.
            (r#"{s:"MARKER"}"#, 5, 0xff),
            // A bool body that isn't 0 or 1.
            (r#"{b:true,s:"MARKER"}"#, -2, 2),
            // A union tag out of range.
            (r#"{u:1::(int64|string),s:"MARKER"}"#, -4, 7),
            // A value of type any (ID 41), which no vector holds.
            (r#""MARKER""#, -2, 41),
        ];
        for (text, off, to) in cases {
            let vals = parse(&src, text);
            let mut bytes = rows(&vals, 1000, usize::MAX);
            let at = bytes
                .windows(6)
                .position(|w| w == b"MARKER")
                .expect("marker found");
            let at = (at as isize + off) as usize;
            bytes[at] = *to;
            let old = by_values(&superdb::Context::new(), &bytes);
            let rctx = Context::new(superdb::Context::new());
            let new = by_reader(&rctx, &bytes);
            let (Err(old), Err(new)) = (old, new) else {
                panic!("{text}: not an error");
            };
            assert_eq!(old.to_string(), new.to_string(), "{text}");
        }
    }

    #[test]
    fn check_agrees_with_decode() {
        // Value::check fails on a body, with the same error, if and only
        // if Value::decode does: each corpus value's body with each byte
        // changed in several ways, and cut short at each byte.
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        let sctx = superdb::Context::new();
        let (mut ok, mut bad) = (0, 0);
        for v in &vals {
            let ty = v.typ(&sctx);
            let body = superdb_vector::types::encode_value(v);
            let mut bodies = Vec::new();
            for i in 0..body.len() {
                bodies.push(body[..i].to_vec());
                for to in [0, 1, 2, 3, 0x7f, 0x80, 0xff, body[i].wrapping_add(1)] {
                    let mut b = body.clone();
                    b[i] = to;
                    bodies.push(b);
                }
            }
            bodies.push(body);
            for b in &bodies {
                let check = superdb::Value::check(&sctx, &ty, b).map_err(|e| e.to_string());
                let decode = superdb::Value::decode(&sctx, &ty, b)
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                assert_eq!(check, decode, "{v:?} {b:?}");
                if check.is_ok() {
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
        }
        assert!(ok > 100 && bad > 100, "{ok} {bad}");
    }

    #[test]
    fn unbuildable_types_fail() {
        // A typedef table whose union has a member twice is malformed, and
        // a union with a member of a type that has no values yet can't be
        // built: both are errors, where the vector builders panicked.  The
        // union int64|string is typedef 4 (union), 2 members, IDs 8 and 29.
        let src = superdb::Context::new();
        let vals = parse(&src, r#"{u:1::(int64|string)}"#);
        for (to, want) in [(8, "malformed BSUP"), (9, "no vector holds int128")] {
            let mut bytes = rows(&vals, 1000, usize::MAX);
            let at = bytes
                .windows(4)
                .position(|w| w == [4, 2, 8, 29])
                .expect("union typedef found");
            bytes[at + 3] = to;
            let rctx = Context::new(superdb::Context::new());
            let err = by_reader(&rctx, &bytes).expect_err("an error");
            assert!(err.to_string().contains(want), "{to}: {err}");
        }
        // An empty array of any, which no vector holds though the value's
        // body (no elements) is fine.  [int64] is typedef 1 (array) of 8.
        let vals = parse(&src, "[]::[int64]");
        let mut bytes = rows(&vals, 1000, usize::MAX);
        let at = bytes
            .windows(2)
            .rposition(|w| w == [1, 8])
            .expect("array typedef found");
        bytes[at + 1] = 41;
        let rctx = Context::new(superdb::Context::new());
        let err = by_reader(&rctx, &bytes).expect_err("an error");
        assert!(err.to_string().contains("no vector holds any"), "{err}");
    }

    #[test]
    fn corrupt_row_frames_dont_panic() {
        // Randomly corrupted files of row frames (bytes changed, cut short,
        // or a type ID pointed elsewhere) are read or fail, never panic.
        use crate::vhash::tests::Rng;
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        let files: Vec<Vec<u8>> = [1, 3, 1000]
            .iter()
            .map(|&frame| rows(&vals, frame, 5))
            .collect();
        let mut rng = Rng(0xd1b54a32d192ed03);
        let cases = superdb_testutil::scaled(3000, 100_000);
        for case in 0..cases {
            let mut bytes = rng.pick(&files).clone();
            for _ in 0..rng.below(3) + 1 {
                let at = rng.below(bytes.len());
                bytes[at] = match rng.below(4) {
                    // Small values are type IDs, tags and lengths.
                    0 => rng.below(64) as u8,
                    1 => bytes[at].wrapping_add(1),
                    2 => bytes[at].wrapping_sub(1),
                    _ => rng.next() as u8,
                };
            }
            if rng.below(8) == 0 {
                bytes.truncate(rng.below(bytes.len()));
            }
            let rctx = Context::new(superdb::Context::new());
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = by_reader(&rctx, &bytes);
            }));
            assert!(r.is_ok(), "case {case} panicked on {bytes:?}");
        }
    }

    /// What a reader gives of a file: each vector's kind and values with
    /// their types, then the error that ended it, if any, or the panic.
    #[derive(Debug, PartialEq)]
    struct Read {
        vecs: Vec<(String, Vec<String>)>,
        end: Option<String>,
    }

    /// Reads `bytes` with `readers` threads and `pushdown`, as a seekable
    /// file or as a stream.
    fn read_with(bytes: &[u8], readers: usize, pushdown: &Pushdown, stream: bool) -> Read {
        read_with_budget(bytes, readers, pushdown, stream, DEFAULT_BUDGET).0
    }

    /// [`read_with`] with a budget of `budget` bytes, and the most bytes
    /// charged at once and for one frame.
    fn read_with_budget(
        bytes: &[u8],
        readers: usize,
        pushdown: &Pushdown,
        stream: bool,
        budget: u64,
    ) -> (Read, (u64, u64)) {
        let rctx = Context::new(superdb::Context::new());
        let pushdown = Pushdown {
            concurrent_readers: readers,
            ..pushdown.clone()
        };
        let frames: Box<dyn FrameIter> = if stream {
            Box::new(Stream::new(std::io::Cursor::new(bytes.to_vec())))
        } else {
            Box::new(Seekable::new(Arc::new(bytes.to_vec())))
        };
        let mut r = Reader::with_budget(&rctx, frames, pushdown, budget);
        // The reader drops its state at the end, so it's held here.
        let shared = r.shared();
        let threads = r.threads();
        let mut out = Read {
            vecs: Vec::new(),
            end: None,
        };
        loop {
            match catch_unwind(AssertUnwindSafe(|| r.pull(false))) {
                Ok(Ok(Some(vec))) => out.vecs.push((format!("{:?}", vec.kind()), show(&vec))),
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    out.end = Some(e.to_string());
                    break;
                }
                Err(p) => {
                    let msg = p
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()));
                    out.end = Some(format!("panic: {msg:?}"));
                    break;
                }
            }
        }
        let charges = shared.map_or((0, 0), |s| {
            let st = s.lock();
            (st.peak, st.largest)
        });
        drop(r);
        if let Some(t) = threads {
            assert!(t.upgrade().is_none(), "reader threads still running");
        }
        (out, charges)
    }

    /// The values as BSUP column frames of at most `cap` values, pushed
    /// `push` values at a time.
    fn cols(sctx: &superdb::Context, vals: &[superdb::Value], cap: u64, push: usize) -> Vec<u8> {
        let mut w = superdb_vector::bsup::ColumnWriter::with_cap(Vec::new(), cap);
        for chunk in vals.chunks(push.max(1)) {
            if let Some(vec) = superdb_vector::from_values(sctx, chunk) {
                w.push(&vec).unwrap();
            }
        }
        w.close().unwrap()
    }

    /// Values whose named types are defined differently from MORE's, so
    /// files that follow it rebind the names.
    const REBOUND: &str = r#"
type id=string
{a:["x"::id],b:map{"k"::id:[set["y"::id]]}}
type eid=error(id)
{e:error("z"::id)::eid}
"#;

    /// A filter of values by their text, which keeps about half.
    struct HalfFilter;

    impl crate::expr::Evaluator for HalfFilter {
        fn eval(&mut self, this: &Any) -> Any {
            let sctx = superdb::Context::new();
            let keep: Vec<superdb::Value> = to_values(this)
                .unwrap()
                .iter()
                .map(|v| {
                    let h = format!("{v:?}")
                        .bytes()
                        .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
                    superdb::Value::Bool(h % 2 == 0)
                })
                .collect();
            superdb_vector::from_values(&sctx, &keep).unwrap()
        }
    }

    fn half_filter(readers: usize) -> DataFilter {
        DataFilter::new(
            Projection::all(),
            (0..readers)
                .map(|_| Box::new(HalfFilter) as BoxEval)
                .collect(),
        )
    }

    #[test]
    fn concurrent_same_as_serial() {
        // Random files of row frames, column frames and control frames,
        // with named types rebound from file to file and with corrupted
        // bytes, read with one thread and with several, as files and as
        // streams, with and without pushdown: the same vectors, in the
        // same order, and the same error.
        use crate::vhash::tests::Rng;
        let src = superdb::Context::new();
        let mut vals = parse(&src, CORPUS);
        vals.extend(parse(&src, MORE));
        let src2 = superdb::Context::new();
        let rebound = parse(&src2, REBOUND);
        let pushdowns = [
            Pushdown::default(),
            Pushdown {
                projection: Projection::new(&[vec!["a".into()]]),
                ..Pushdown::default()
            },
            Pushdown {
                data_filter: Some(half_filter(3)),
                ..Pushdown::default()
            },
        ];
        let mut rng = Rng(0x9e3779b97f4a7c15);
        let cases = superdb_testutil::scaled(150, 3000);
        let mut errors = 0;
        for case in 0..cases {
            let mut bytes = Vec::new();
            for _ in 0..rng.below(4) + 1 {
                let (sctx, vals) = if rng.below(3) == 0 {
                    (&src2, &rebound)
                } else {
                    (&src, &vals)
                };
                let frame = *rng.pick(&[1, 2, 3, 7, 1000]);
                bytes.extend(match rng.below(3) {
                    0 => cols(sctx, vals, frame as u64, rng.below(5) + 1),
                    _ => rows(vals, frame, rng.below(vals.len() + 1)),
                });
            }
            if rng.below(2) == 0 {
                for _ in 0..rng.below(3) + 1 {
                    let at = rng.below(bytes.len());
                    bytes[at] = match rng.below(3) {
                        0 => rng.below(64) as u8,
                        1 => bytes[at].wrapping_add(1),
                        _ => rng.next() as u8,
                    };
                }
                if rng.below(8) == 0 {
                    bytes.truncate(rng.below(bytes.len()));
                }
            }
            let pushdown = rng.pick(&pushdowns);
            let stream = rng.below(4) == 0;
            let want = read_with(&bytes, 1, pushdown, stream);
            for readers in [2, 5] {
                let got = read_with(&bytes, readers, pushdown, stream);
                assert_eq!(want, got, "case {case} with {readers} readers");
            }
            errors += usize::from(want.end.is_some());
        }
        // The cases test errors and values both.
        assert!(errors > cases / 10 && errors < cases * 9 / 10, "{errors}");
    }

    #[test]
    fn first_error_in_frame_order_wins() {
        // Frames 1 and 3 (of one value each) fail differently; frame 1's
        // error comes after frame 0's vector, however the threads race.
        let src = superdb::Context::new();
        let vals = parse(
            &src,
            r#"{s:"MARKER0"} {s:"MARKER1"} {s:"MARKER2"} {s:"MARKER3"}"#,
        );
        let mut bytes = rows(&vals, 1, usize::MAX);
        let mark = |b: &[u8], n: u8| {
            b.windows(7)
                .position(|w| w == [b'M', b'A', b'R', b'K', b'E', b'R', b'0' + n])
                .unwrap()
        };
        let at = mark(&bytes, 1);
        bytes[at] = 0xff; // invalid UTF-8
        let at = mark(&bytes, 3);
        bytes[at - 2] = 41; // a value of type any
        let want = read_with(&bytes, 1, &Pushdown::default(), false);
        assert_eq!(want.vecs.len(), 1);
        assert!(want.end.as_ref().unwrap().contains("UTF-8"), "{want:?}");
        for _ in 0..50 {
            assert_eq!(want, read_with(&bytes, 4, &Pushdown::default(), false));
        }
    }

    /// Frames of `n` row frames, counting the frames read.
    fn counted(n: usize) -> (Box<dyn FrameIter>, Arc<std::sync::atomic::AtomicUsize>) {
        struct Counted(Seekable, Arc<std::sync::atomic::AtomicUsize>);
        impl FrameIter for Counted {
            fn next_frame(&mut self) -> superdb::Result<Option<Frame>> {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.0.next_frame()
            }
            fn fused_type(
                &mut self,
                sctx: &superdb::Context,
            ) -> superdb::Result<Option<superdb::Type>> {
                self.0.fused_type(sctx)
            }
        }
        let src = superdb::Context::new();
        let vals: Vec<_> = (0..n as i64).map(superdb::Value::Int64).collect();
        let bytes = rows(&vals, 1, usize::MAX);
        let _ = src;
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let frames = Counted(Seekable::new(Arc::new(bytes)), count.clone());
        (Box::new(frames), count)
    }

    #[test]
    fn stopping_ends_the_threads() {
        // Done, cancellation and dropping the reader partway each stop the
        // reader's threads and wait for them to end.
        for how in ["done", "cancel", "drop"] {
            let rctx = Context::new(superdb::Context::new());
            let (frames, _) = counted(1000);
            let pushdown = Pushdown {
                concurrent_readers: 4,
                ..Pushdown::default()
            };
            let mut r = Reader::from_frames(&rctx, frames, pushdown);
            assert!(r.pull(false).unwrap().is_some());
            assert!(r.pull(false).unwrap().is_some());
            let threads = r.threads().unwrap();
            assert!(threads.upgrade().is_some());
            match how {
                "done" => {
                    assert!(r.pull(true).unwrap().is_none());
                    assert!(r.pull(false).unwrap().is_none());
                }
                "cancel" => {
                    rctx.cancel();
                    let err = r.pull(false).expect_err("canceled");
                    assert_eq!(err.to_string(), "context canceled");
                }
                _ => drop(r),
            }
            assert!(threads.upgrade().is_none(), "{how}: threads still running");
        }
    }

    #[test]
    fn frames_in_flight_are_bounded() {
        // With 3 threads, at most 6 frames are read and not yet taken
        // (plus the read that finds the end), however long the puller
        // waits.  The wait only gives the threads time to read ahead.
        let rctx = Context::new(superdb::Context::new());
        let (frames, count) = counted(100);
        let pushdown = Pushdown {
            concurrent_readers: 3,
            ..Pushdown::default()
        };
        let mut r = Reader::from_frames(&rctx, frames, pushdown);
        for taken in 1..=5 {
            assert!(r.pull(false).unwrap().is_some());
            std::thread::sleep(std::time::Duration::from_millis(20));
            let read = count.load(std::sync::atomic::Ordering::SeqCst);
            assert!(read <= taken + 6, "{read} frames read, {taken} taken");
        }
        let mut n = 5;
        while r.pull(false).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 100);
    }

    #[test]
    fn frames_in_flight_are_bounded_by_bytes() {
        // Row frames of 2000 int64s, each about 10 KB in the file and 16 KB
        // as a vector, read by 8 threads with budgets of no frame, of about
        // two frames, and of about five.  The bytes charged exceed the
        // budget by at most a frame or two: a frame is read only while the
        // budget isn't spent, and a vector may come out larger than its
        // estimate.  A frame larger than the budget is read on its own: with
        // a budget of one byte, one frame at a time is read and decoded
        // (without the budget, the threads have several at once).
        let vals: Vec<_> = (0..100_000i64).map(superdb::Value::Int64).collect();
        let bytes = rows(&vals, 2000, usize::MAX);
        let want = read_with(&bytes, 1, &Pushdown::default(), false);
        assert_eq!(want.vecs.len(), 50);
        for budget in [1, 40_000, 100_000] {
            for _ in 0..20 {
                let (got, (peak, largest)) =
                    read_with_budget(&bytes, 8, &Pushdown::default(), false, budget);
                assert_eq!(want, got);
                assert!(largest >= 16_000, "{largest}");
                if budget == 1 {
                    // One frame at a time.
                    assert!(peak <= largest, "{peak} > {largest}");
                } else {
                    assert!(peak < budget + 2 * largest, "{peak} for {budget}");
                }
            }
        }
    }
}
