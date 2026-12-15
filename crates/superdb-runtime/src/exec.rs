//! Running a query (Go's `runtime/exec`): the environment a query reads
//! its inputs from, and [`Query`], which builds a compiled DAG and pulls
//! its outputs.
//!
//! The environment opens inputs through `superdb_sio::anyio`, which
//! detects the format of an input when it isn't given.  An input is read
//! a batch of values at a time, as the query pulls them.

use std::collections::HashMap;
use std::sync::Arc;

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
    sources: HashMap<String, Arc<[u8]>>,
    /// The options of the readers of inputs (Go's `ReaderOpts`), whose
    /// format and delimiter a file scan may override.
    pub reader_opts: ReaderOpts,
    /// Report an input that can't be opened and go on to the next (Go's
    /// `IgnoreOpenErrors`, `super -e=false`).
    pub ignore_open_errors: bool,
    /// Read "stdio:stdin" (and "-"), when no source was added for it,
    /// from this process's standard input, as a stream (as the `super`
    /// command does).  Otherwise it is a file of that name.
    pub stream_stdin: bool,
}

impl Environment {
    /// Returns an environment with no sources but local files.
    pub fn new() -> Environment {
        Environment::default()
    }

    /// Makes `path` read `bytes` (as Go's in-memory `storage` sources do
    /// for "stdio:stdin" in the ztests).
    pub fn add_source(&mut self, path: &str, bytes: Vec<u8>) {
        self.sources.insert(path.to_string(), bytes.into());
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
        let input = match self.sources.get(path) {
            Some(b) => Input::from_bytes(b.clone()),
            None if self.stream_stdin && path == "stdio:stdin" => {
                Input::from_reader(std::io::stdin())
            }
            None if remote_scheme(path).is_some() => {
                let scheme = remote_scheme(path).expect("remote");
                return Err(unsupported_error(&format!("{scheme} input")));
            }
            None => {
                let file = local_path(path);
                let f = std::fs::File::open(file).map_err(|e| open_error(file, &e))?;
                Input::from_seekable(GoFile::new(f, file))
            }
        };
        let mut opts = self.reader_opts.clone();
        if !format.is_empty() {
            opts.format = format.to_string();
        }
        // Go's setDelim takes the delimiter's first byte as a rune.
        if let Some(&c) = delim.as_bytes().first() {
            opts.csv.delim = char::from(c);
        }
        let input = anyio::gunzip(input).map_err(sio_error)?;
        let reader = anyio::new_reader(&rctx.sctx, input, &opts).map_err(sio_error)?;
        Ok(Box::new(ValuesReader::new(rctx, reader)))
    }
}

/// The scheme of a path that names a remote object, which Go's storage
/// engine reads over HTTP or from S3 ("http", "https", or "s3"), or
/// `None` for a local path.
pub fn remote_scheme(path: &str) -> Option<&'static str> {
    ["http", "https", "s3"].into_iter().find(|scheme| {
        path.len() > scheme.len() + 3
            && path[..scheme.len()].eq_ignore_ascii_case(scheme)
            && path[scheme.len()..].starts_with("://")
    })
}

/// The local file a path names: the path itself, or the path of a
/// "file:" URI (as Go's `storage.ParseURI` reads "file:/a/b" and
/// "file:///a/b").
pub fn local_path(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix("file://") {
        if rest.starts_with('/') {
            return rest;
        }
    } else if let Some(rest) = path.strip_prefix("file:")
        && rest.starts_with('/')
    {
        return rest;
    }
    path
}

/// Go's error for a file that can't be opened, from its local storage
/// engine: "file does not exist" for a missing file (Go's
/// `fs.ErrNotExist`), else Go's `*fs.PathError` ("open /abs/path:
/// reason", with the system's reason in Go's lowercase wording).
fn open_error(path: &str, e: &std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        return Error::new("file does not exist");
    }
    Error::new(format!("open {}: {}", go_abs(path), go_reason(e)))
}

/// The system's reason for `e` in Go's wording: the C library's message
/// with its first letter in lower case, without the " (os error N)" Rust
/// appends.
fn go_reason(e: &std::io::Error) -> String {
    let reason = e.to_string();
    let reason = match reason.rfind(" (os error ") {
        Some(i) => &reason[..i],
        None => &reason,
    };
    let mut c = reason.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// A local file whose read and seek errors read as Go's `*fs.PathError`
/// for the file's absolute path (e.g., "read /a/b: is a directory"), as
/// Go's local storage engine, which opens files by absolute path,
/// reports them.
struct GoFile {
    file: std::fs::File,
    name: String,
}

impl GoFile {
    fn new(file: std::fs::File, path: &str) -> GoFile {
        GoFile {
            file,
            name: go_abs(path),
        }
    }

    fn error(&self, op: &str, e: std::io::Error) -> std::io::Error {
        std::io::Error::new(e.kind(), format!("{op} {}: {}", self.name, go_reason(&e)))
    }
}

impl std::io::Read for GoFile {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(b).map_err(|e| self.error("read", e))
    }
}

impl std::io::Seek for GoFile {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.file.seek(pos).map_err(|e| self.error("seek", e))
    }
}

/// Go's `os.Getwd`: `$PWD` if it's absolute and names the working
/// directory (so a path through a symbolic link stays as the shell has
/// it), else the working directory's path.
fn go_getwd() -> Option<String> {
    #[cfg(unix)]
    if let Some(pwd) = pwd_if_cwd() {
        return Some(pwd);
    }
    Some(std::env::current_dir().ok()?.display().to_string())
}

/// `$PWD`, if it's absolute and names the working directory.
#[cfg(unix)]
fn pwd_if_cwd() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let dot = std::fs::metadata(".").ok()?;
    let pwd = std::env::var("PWD").ok()?;
    let m = std::fs::metadata(&pwd).ok()?;
    (pwd.starts_with('/') && m.dev() == dot.dev() && m.ino() == dot.ino()).then_some(pwd)
}

/// Go's `filepath.Abs`: `path` joined to the working directory if it's
/// relative, then cleaned (Go's `filepath.Clean`).
pub fn go_abs(path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        match go_getwd() {
            Some(dir) => format!("{dir}/{path}"),
            None => return path.to_string(),
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for p in joined.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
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

/// A puller of the values of a reader in batches, which reads them as
/// they're pulled (Go's `sbuf.Dematerializer` over a reader).  Unlike
/// Go's, it returns the values before an error, then the error, rather
/// than dropping the batch they're in.  The values are built in the
/// query's context.
struct ValuesReader {
    rctx: Arc<Context>,
    /// The context of the values' types.
    sctx: superdb::Context,
    /// The reader, until it's read to its end or failed.
    reader: Option<anyio::BoxReader>,
    /// The error that ended the input, to return after the values before
    /// it.
    err: Option<Error>,
}

impl ValuesReader {
    fn new(rctx: &Arc<Context>, reader: anyio::BoxReader) -> ValuesReader {
        ValuesReader {
            rctx: rctx.clone(),
            sctx: rctx.sctx.clone(),
            reader: Some(reader),
            err: None,
        }
    }
}

impl Puller for ValuesReader {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.reader = None;
            self.err = None;
            return Ok(None);
        }
        if let Some(err) = self.err.take() {
            return Err(err);
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        let mut b = DynamicValueBuilder::new();
        let mut n = 0;
        while n < BATCH_VALUES {
            match reader.read() {
                Ok(Some(v)) => {
                    // write_value translates types from self.sctx.
                    b.write_value(&self.sctx, &v);
                    n += 1;
                }
                Ok(None) => {
                    self.reader = None;
                    break;
                }
                Err(e) => {
                    self.reader = None;
                    self.err = Some(sio_error(e));
                    break;
                }
            }
        }
        if n == 0 {
            return match self.err.take() {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }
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
