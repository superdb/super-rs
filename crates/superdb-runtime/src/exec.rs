//! Running a query (Go's `runtime/exec`): the environment a query reads
//! its inputs from, and [`Query`], which builds a compiled DAG and pulls
//! its outputs.
//!
//! The environment opens inputs through `superdb_sio::anyio`, which
//! detects the format of an input when it isn't given.  It reads an input
//! whole when it opens it, where Go streams it.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use superdb::Value;
use superdb_dag::Main;
use superdb_sio::anyio::{self, Input, ReaderOpts};
use superdb_vector::{Any, DynamicValueBuilder};

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};
use crate::op::{Mux, Outputs};
use crate::rungen::Builder;
use crate::vio::{BoxPuller, Puller};

/// The number of values in a batch read from an input (Go's
/// `sbuf.PullerBatchValues`).
const BATCH_VALUES: usize = 100;

/// Where a query's inputs come from (Go's `exec.Environment`).  An input
/// is either a source added with [`Environment::add_source`] (e.g.,
/// "stdio:stdin") or a local file.
#[derive(Default)]
pub struct Environment {
    sources: HashMap<String, Arc<Vec<u8>>>,
    /// The options of the readers of inputs (Go's `ReaderOpts`), whose
    /// format and delimiter a file scan may override.
    pub reader_opts: ReaderOpts,
}

impl Environment {
    /// Returns an environment with no sources but local files.
    pub fn new() -> Environment {
        Environment::default()
    }

    /// Makes `path` read `bytes` (as Go's in-memory `storage` sources do
    /// for "stdio:stdin" in the ztests).
    pub fn add_source(&mut self, path: &str, bytes: Vec<u8>) {
        self.sources.insert(path.to_string(), Arc::new(bytes));
    }

    /// Opens `path` as a reader of `format` (Go's `Environment.Open`),
    /// with `delim`, if it isn't empty, as the CSV delimiter.  Errors,
    /// whether from opening or later from reading, are prefixed with the
    /// path.
    pub fn open(
        &self,
        rctx: &Arc<Context>,
        path: &str,
        format: &str,
        delim: &str,
    ) -> Result<BoxPuller> {
        let path = if path == "-" { "stdio:stdin" } else { path };
        self.open_reader(rctx, path, format, delim)
            .map(|r| Box::new(ErrorPrefix::new(r, path)) as BoxPuller)
            .map_err(|e| e.prefixed(path))
    }

    fn open_reader(
        &self,
        rctx: &Arc<Context>,
        path: &str,
        format: &str,
        delim: &str,
    ) -> Result<BoxPuller> {
        let bytes = match self.sources.get(path) {
            Some(b) => b.clone(),
            None => Arc::new(std::fs::read(path)?),
        };
        let mut opts = self.reader_opts.clone();
        if !format.is_empty() {
            opts.format = format.to_string();
        }
        // Go's setDelim takes the delimiter's first byte as a rune.
        if let Some(&c) = delim.as_bytes().first() {
            opts.csv.delim = char::from(c);
        }
        let input = anyio::gunzip(Input::new(bytes)).map_err(sio_error)?;
        let reader = anyio::new_reader(&rctx.sctx, input, &opts).map_err(sio_error)?;
        Ok(read_values(rctx, reader))
    }
}

/// The runtime's error for an error of `superdb_sio`.
pub fn sio_error(e: superdb_sio::Error) -> Error {
    if e.is_unsupported() {
        // The message of an unsupported error is what isn't supported.
        let what = e.to_string();
        let what = what
            .strip_prefix("not yet supported by the Rust port: ")
            .unwrap_or(&what);
        return unsupported_error(what);
    }
    Error::new(e.to_string())
}

/// Reads all of `reader`'s values, as Go's reader would as the query
/// pulls them, and returns a puller of them in batches followed by the
/// error that ended the input, if any.  The values are built in the
/// query's context.
fn read_values(rctx: &Arc<Context>, mut reader: anyio::BoxReader) -> BoxPuller {
    let mut values = Vec::new();
    let mut err = None;
    loop {
        match reader.read() {
            Ok(Some(v)) => values.push(v),
            Ok(None) => break,
            Err(e) => {
                err = Some(sio_error(e));
                break;
            }
        }
    }
    Box::new(ValuesReader::new(rctx, values, err))
}

/// A puller of values read from an input, in batches, followed by the
/// error that ended the input, if any (Go's `sbuf.Dematerializer` over a
/// reader).  Unlike Go's, it returns the values before an error rather
/// than dropping the batch they're in.
struct ValuesReader {
    rctx: Arc<Context>,
    /// The context of the values' types.
    sctx: superdb::Context,
    values: VecDeque<Value>,
    err: Option<Error>,
}

impl ValuesReader {
    fn new(rctx: &Arc<Context>, values: Vec<Value>, err: Option<Error>) -> ValuesReader {
        ValuesReader {
            rctx: rctx.clone(),
            sctx: rctx.sctx.clone(),
            values: values.into(),
            err,
        }
    }
}

impl Puller for ValuesReader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.values.clear();
            self.err = None;
            return Ok(None);
        }
        if self.values.is_empty() {
            return match self.err.take() {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }
        let n = self.values.len().min(BATCH_VALUES);
        let mut b = DynamicValueBuilder::new();
        for v in self.values.drain(..n) {
            b.write_value(&self.sctx, &v);
        }
        // write_value translates types from self.sctx; build in the query's.
        Ok(Some(b.build(&self.rctx.sctx)))
    }
}

/// Prefixes a puller's errors with a path (Go's
/// `errorPrefixConcurrentPuller`).
struct ErrorPrefix {
    puller: BoxPuller,
    prefix: String,
}

impl ErrorPrefix {
    fn new(puller: BoxPuller, prefix: &str) -> ErrorPrefix {
        ErrorPrefix {
            puller,
            prefix: prefix.to_string(),
        }
    }
}

impl Puller for ErrorPrefix {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        self.puller.pull(done).map_err(|e| e.prefixed(&self.prefix))
    }
}

/// A running query (Go's `exec.Query`): it builds a compiled DAG and
/// returns the query's outputs from its mux, each a labeled vector or a
/// labeled end of channel (see [`Mux`]).
pub struct Query {
    rctx: Arc<Context>,
    mux: Mux,
}

impl Query {
    /// Builds `main` to run in `rctx`, reading inputs from `env`.
    pub fn new(rctx: &Arc<Context>, env: Arc<Environment>, main: &Main) -> Result<Query> {
        let outputs = Arc::new(Outputs::new());
        let mut b = Builder::new(rctx, env, outputs.clone());
        let leaves = b.build(main)?;
        Ok(Query {
            rctx: rctx.clone(),
            mux: Mux::new(rctx, outputs, leaves),
        })
    }
}

impl Puller for Query {
    /// Returns the next output.  `pull(true)` stops the query by canceling
    /// it, as Go's `Query.Pull` does.  A query that reached a part of the
    /// runtime not ported yet fails (see [`Context::unsupported`]) and is
    /// canceled, so its threads stop.
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.rctx.cancel();
        }
        let res = self.mux.pull(done);
        if let Err(err) = self.rctx.check_unsupported() {
            self.rctx.cancel();
            return Err(err);
        }
        res
    }
}
