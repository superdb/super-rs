//! The S3 storage engine (Go's `pkg/storage/s3.go` and `pkg/s3io`), on
//! the `object_store` crate (P4-PLAN.md, decision 3).
//!
//! # Configuration
//!
//! As Go's, from the environment: `AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION` and
//! `AWS_ENDPOINT_URL_S3` (a server other than AWS, such as rustfs or
//! MinIO, addressed path-style), and otherwise the shared AWS files:
//! credentials from `~/.aws/credentials` and the region from
//! `~/.aws/config` (`AWS_SHARED_CREDENTIALS_FILE`, `AWS_CONFIG_FILE` and
//! `AWS_PROFILE` move them), and the instance, container and web identity
//! credentials that `object_store` gets.  Go's SDK reads a few more
//! settings from the shared files (SSO, `credential_process`, assumed
//! roles), which this doesn't (port/DIVERGENCES.md).
//!
//! # Concurrency
//!
//! [`Engine`] calls are synchronous; `object_store` is async.  The engine
//! runs its requests on a small tokio runtime of its own and waits for
//! them, so it works the same from a plain thread, a query's thread or a
//! task of the service's runtime.
//!
//! # Differences from Go
//!
//! * `put_if_not_exists` is a conditional write (`If-None-Match: *`), so
//!   two writers racing for one journal entry can't both win (Go returns
//!   `ErrNotSupported` and its journal falls back to a plain put that
//!   loses commits: Go issues #2686 and #2546).
//! * A [`Writer`] that is dropped without being closed aborts its
//!   multipart upload, so no parts are left behind, and publishes
//!   nothing.  Go's `s3io.Writer` completes whatever it was given when it
//!   is closed, and leaves the upload open if it never is.
//! * `list` returns names sorted, as the [`Engine`] trait asks (S3 lists
//!   keys in order, then common prefixes; Go appends the prefixes last).

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;
use futures::StreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::{
    GetOptions, GetRange, MultipartUpload, ObjectStore, ObjectStoreExt, PutMode, PutOptions,
    PutPayload,
};
use tokio::task::JoinHandle;

use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, ErrorKind, Result};

/// The size of the parts of a multipart upload, and the most a [`Writer`]
/// buffers before it starts one (Go's `s3manager.DefaultUploadPartSize`;
/// S3's smallest part but the last).
const PART_SIZE: usize = 5 << 20;

/// How many parts of one upload may be in flight at once (Go's
/// `s3manager.DefaultUploadConcurrency`).
const UPLOAD_CONCURRENCY: usize = 5;

/// How many chunks of a streaming read are buffered ahead of the reader.
const READ_AHEAD: usize = 8;

/// The S3 storage engine (Go's `S3Engine`).  It's cheap to make: it
/// connects to a bucket the first time it's used.
#[derive(Default)]
pub struct S3Engine {
    config: S3Config,
    stores: Mutex<HashMap<String, Arc<AmazonS3>>>,
}

/// Settings of an [`S3Engine`] that override the environment's (for tests,
/// which talk to their own server without changing the process's
/// environment).
#[derive(Clone, Debug, Default)]
pub struct S3Config {
    /// The server's URL, as `AWS_ENDPOINT_URL_S3`.
    pub endpoint: Option<String>,
    /// `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.
    pub access_key: Option<(String, String)>,
    /// `AWS_REGION`.
    pub region: Option<String>,
}

impl S3Engine {
    /// Returns an engine configured from the environment (Go's `NewS3`).
    pub fn new() -> S3Engine {
        S3Engine::default()
    }

    /// Returns an engine configured from the environment and `config`.
    pub fn with_config(config: S3Config) -> S3Engine {
        S3Engine {
            config,
            stores: Mutex::default(),
        }
    }

    /// The store for `uri`'s bucket and `uri`'s key in it.
    fn locate(&self, uri: &Uri) -> Result<(Arc<AmazonS3>, Path)> {
        let Uri::Remote(r) = uri else {
            return Err(Error::other(format!(
                "{uri}: path is not a valid s3 location"
            )));
        };
        if r.scheme != "s3" {
            return Err(Error::other(format!(
                "{uri}: path is not a valid s3 location"
            )));
        }
        let bucket = r.host();
        if bucket.is_empty() {
            // Go's SDK refuses the request ("minimum field size of 1,
            // HeadObjectInput.Bucket").
            return Err(Error::other("missing bucket name"));
        }
        let mut stores = self.stores.lock().unwrap_or_else(|e| e.into_inner());
        let store = match stores.get(&bucket) {
            Some(s) => s.clone(),
            None => {
                let s = Arc::new(builder(&bucket, &self.config).build().map_err(s3_error)?);
                stores.insert(bucket, s.clone());
                s
            }
        };
        Ok((store, key_path(&r.path())))
    }
}

/// The object_store path of an S3 key, given as a URI's path (with a
/// leading slash).
fn key_path(path: &str) -> Path {
    let key = path.trim_matches('/');
    Path::parse(key).unwrap_or_else(|_| Path::from(key))
}

/// The builder of the store for `bucket`, from `config`, the environment
/// and the shared AWS files.
fn builder(bucket: &str, config: &S3Config) -> AmazonS3Builder {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut b = AmazonS3Builder::from_env().with_bucket_name(bucket);
    let profile = env("AWS_PROFILE")
        .or_else(|| env("AWS_DEFAULT_PROFILE"))
        .unwrap_or_else(|| "default".to_string());
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    if env("AWS_ACCESS_KEY_ID").is_none() {
        let file = env("AWS_SHARED_CREDENTIALS_FILE")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".aws/credentials")));
        if let Some(s) = file.and_then(|f| ini_section(&f, &profile))
            && let (Some(id), Some(secret)) =
                (s.get("aws_access_key_id"), s.get("aws_secret_access_key"))
        {
            b = b.with_access_key_id(id).with_secret_access_key(secret);
            if let Some(t) = s.get("aws_session_token") {
                b = b.with_token(t);
            }
        }
    }
    if env("AWS_REGION").is_none() && env("AWS_DEFAULT_REGION").is_none() {
        let file = env("AWS_CONFIG_FILE")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".aws/config")));
        let section = if profile == "default" {
            profile.clone()
        } else {
            format!("profile {profile}")
        };
        if let Some(region) = file
            .and_then(|f| ini_section(&f, &section))
            .and_then(|s| s.get("region").cloned())
        {
            b = b.with_region(region);
        }
    }
    // Go's s3io sends requests to AWS_ENDPOINT_URL_S3 path-style (which
    // object_store does for an endpoint by default) and allows plain HTTP
    // there.
    if let Some(e) = &config.endpoint {
        b = b.with_config(object_store::aws::AmazonS3ConfigKey::S3Endpoint, e);
    }
    if let Some((id, secret)) = &config.access_key {
        b = b.with_access_key_id(id).with_secret_access_key(secret);
    }
    if let Some(r) = &config.region {
        b = b.with_region(r);
    }
    let endpoint = config
        .endpoint
        .clone()
        .or_else(|| env("AWS_ENDPOINT_URL_S3"));
    if endpoint.is_some_and(|e| e.starts_with("http://")) {
        b = b.with_allow_http(true);
    }
    b
}

/// The keys and values of section `name` of the INI file at `path` (the
/// format of the shared AWS files).
fn ini_section(path: &std::path::Path, name: &str) -> Option<HashMap<String, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut found = None;
    let mut cur: Option<HashMap<String, String>> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            if let Some(c) = cur.take() {
                found = Some(c);
                break;
            }
            if sec.trim() == name {
                cur = Some(HashMap::new());
            }
            continue;
        }
        if let Some(c) = cur.as_mut()
            && let Some((k, v)) = line.split_once('=')
        {
            c.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    found.or(cur)
}

/// The engine's tokio runtime.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("superdb-s3")
            .enable_all()
            .build()
            .expect("starting the S3 engine's runtime")
    })
}

/// Runs `f` on the engine's runtime and waits for it.  Spawning, rather
/// than the runtime's `block_on`, works from inside another tokio runtime
/// too (a task of the service).
fn run<F>(f: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    wait(runtime().spawn(f))
}

/// Waits for a task of the engine's runtime, resuming its panic if it
/// panicked.
fn wait<T: Send + 'static>(h: JoinHandle<T>) -> T {
    match futures::executor::block_on(h) {
        Ok(v) => v,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => panic!("the S3 engine's runtime stopped: {e}"),
    }
}

/// The [`Error`] of an object_store error: Go's `fs.ErrNotExist` for a
/// missing object (Go's `s3Err`), [`ErrorKind::Exists`] for a lost
/// conditional write.
fn s3_error(e: object_store::Error) -> Error {
    match e {
        // A missing bucket is reported only when there's a response body
        // to say so (not for HEAD): Go passes the SDK's error through for
        // writes, which are where this shows.
        object_store::Error::NotFound { source, .. }
            if source.to_string().contains("NoSuchBucket") =>
        {
            Error::other("NoSuchBucket: The specified bucket does not exist")
        }
        object_store::Error::NotFound { .. } => Error::not_exist(),
        object_store::Error::AlreadyExists { .. } | object_store::Error::Precondition { .. } => {
            Error::new(ErrorKind::Exists, "file exists")
        }
        e => Error::other(e.to_string()),
    }
}

fn io_err(e: Error) -> io::Error {
    let kind = match e.kind() {
        ErrorKind::NotExist => io::ErrorKind::NotFound,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, e.message().to_string())
}

impl Engine for S3Engine {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        let (store, path) = self.locate(uri)?;
        // Go's NewReader stats the object first, so a missing object fails
        // here rather than on the first read.
        let meta = {
            let (store, path) = (store.clone(), path.clone());
            run(async move { store.head(&path).await }).map_err(s3_error)?
        };
        Ok(Box::new(S3Reader {
            store,
            path,
            size: meta.size,
            pos: 0,
            body: None,
            chunk: Bytes::new(),
        }))
    }

    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        let (store, path) = self.locate(uri)?;
        Ok(Box::new(S3Writer {
            store,
            path,
            buf: Vec::new(),
            upload: None,
            parts: Vec::new(),
            uri: uri.to_string(),
        }))
    }

    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        let (store, path) = self.locate(uri)?;
        let payload = PutPayload::from(Bytes::copy_from_slice(data));
        let opts = PutOptions::from(PutMode::Create);
        run(async move { store.put_opts(&path, payload, opts).await })
            .map(|_| ())
            .map_err(s3_error)
    }

    fn delete(&self, uri: &Uri) -> Result<()> {
        let (store, path) = self.locate(uri)?;
        run(async move {
            // S3 deletes a missing key without complaint; Go heads it
            // first to report it missing.
            store.head(&path).await?;
            store.delete(&path).await
        })
        .map_err(s3_error)
    }

    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        let (store, path) = self.locate(uri)?;
        run(async move {
            // The key itself, as the file engine removes a file, and then
            // every key under it.
            match store.delete(&path).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
                Err(e) => return Err(e),
            }
            let prefix = (!path.as_ref().is_empty()).then_some(&path);
            let locations = store.list(prefix).map(|m| m.map(|m| m.location)).boxed();
            let mut deleted = store.delete_stream(locations);
            while let Some(r) = deleted.next().await {
                match r {
                    Ok(_) | Err(object_store::Error::NotFound { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        })
        .map_err(s3_error)
    }

    fn exists(&self, uri: &Uri) -> Result<bool> {
        let (store, path) = self.locate(uri)?;
        match run(async move { store.head(&path).await }) {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(s3_error(e)),
        }
    }

    fn size(&self, uri: &Uri) -> Result<u64> {
        let (store, path) = self.locate(uri)?;
        run(async move { store.head(&path).await })
            .map(|m| m.size)
            .map_err(s3_error)
    }

    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        let (store, path) = self.locate(uri)?;
        let res = run(async move {
            let prefix = (!path.as_ref().is_empty()).then_some(&path);
            store.list_with_delimiter(prefix).await
        })
        .map_err(s3_error)?;
        let name = |p: &Path| p.filename().unwrap_or_default().to_string();
        let mut infos: Vec<Info> = res
            .objects
            .iter()
            .map(|m| Info {
                name: name(&m.location),
                size: m.size,
            })
            .chain(res.common_prefixes.iter().map(|p| Info {
                name: name(p),
                size: 0,
            }))
            .collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(infos)
    }
}

/// An object open for reading (Go's `s3io.Reader`).  Reads stream the
/// object from the read position with one request, which a seek ends;
/// `read_at` makes a ranged request of its own.
struct S3Reader {
    store: Arc<AmazonS3>,
    path: Path,
    size: u64,
    pos: u64,
    /// The chunks of the streaming request, if one is open.
    body: Option<crossbeam_channel::Receiver<object_store::Result<Bytes>>>,
    /// What's left of the chunk being read.
    chunk: Bytes,
}

impl S3Reader {
    /// Starts streaming the object from the read position.  A task pumps
    /// the response into a bounded channel; dropping the channel's
    /// receiver ends the task and the request.
    fn start(&mut self) -> crossbeam_channel::Receiver<object_store::Result<Bytes>> {
        let (tx, rx) = crossbeam_channel::bounded(READ_AHEAD);
        let (store, path, pos) = (self.store.clone(), self.path.clone(), self.pos);
        runtime().spawn(async move {
            let opts = GetOptions {
                range: Some(GetRange::Offset(pos)),
                ..Default::default()
            };
            let mut stream = match store.get_opts(&path, opts).await {
                Ok(r) => r.into_stream(),
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            while let Some(chunk) = stream.next().await {
                let failed = chunk.is_err();
                // The channel is bounded, so wait for room off the
                // runtime's threads.
                let tx = tx.clone();
                let sent = tokio::task::spawn_blocking(move || tx.send(chunk).is_ok()).await;
                if failed || !matches!(sent, Ok(true)) {
                    return;
                }
            }
        });
        rx
    }
}

impl Read for S3Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.chunk.is_empty() {
            if self.pos >= self.size {
                return Ok(0);
            }
            if self.body.is_none() {
                self.body = Some(self.start());
            }
            let rx = self.body.as_ref().expect("body was just started");
            match rx.recv() {
                Ok(Ok(c)) => self.chunk = c,
                Ok(Err(e)) => {
                    self.body = None;
                    return Err(io_err(s3_error(e)));
                }
                Err(_) => {
                    // The response ended before the object did (the object
                    // shrank or the connection closed): ask again from here.
                    self.body = None;
                    if self.pos >= self.size {
                        return Ok(0);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("{}: unexpected end of object", self.path),
                    ));
                }
            }
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk[..n]);
        self.chunk = self.chunk.slice(n..);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Reader for S3Reader {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.size {
            return Ok(0);
        }
        let end = self.size.min(offset + buf.len() as u64);
        let (store, path) = (self.store.clone(), self.path.clone());
        let b = run(async move { store.get_range(&path, offset..end).await })
            .map_err(|e| io_err(s3_error(e)))?;
        let n = b.len().min(buf.len());
        buf[..n].copy_from_slice(&b[..n]);
        Ok(n)
    }

    fn size(&self) -> Result<u64> {
        Ok(self.size)
    }

    fn seek_to(&mut self, offset: u64) -> io::Result<()> {
        if offset != self.pos {
            self.pos = offset;
            self.body = None;
            self.chunk = Bytes::new();
        }
        Ok(())
    }
}

/// An object being written (Go's `s3io.Writer`): a single put if it's
/// small, else a multipart upload whose parts go up as they fill.  It
/// publishes the object only on [`Writer::close`]; dropped unclosed, it
/// aborts the upload.
struct S3Writer {
    store: Arc<AmazonS3>,
    path: Path,
    buf: Vec<u8>,
    upload: Option<Box<dyn MultipartUpload>>,
    /// The parts in flight, oldest first.
    parts: Vec<JoinHandle<object_store::Result<()>>>,
    uri: String,
}

impl S3Writer {
    /// Sends the buffer as the upload's next part, starting the upload if
    /// need be, and waits while too many parts are in flight.
    fn send_part(&mut self) -> Result<()> {
        if self.upload.is_none() {
            let (store, path) = (self.store.clone(), self.path.clone());
            let up = run(async move { store.put_multipart(&path).await }).map_err(s3_error)?;
            self.upload = Some(up);
        }
        let data = std::mem::take(&mut self.buf);
        let part = self
            .upload
            .as_mut()
            .expect("upload was just started")
            .put_part(PutPayload::from(data));
        self.parts.push(runtime().spawn(part));
        while self.parts.len() >= UPLOAD_CONCURRENCY {
            let h = self.parts.remove(0);
            wait(h).map_err(s3_error)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let Some(mut upload) = self.upload.take() else {
            let (store, path) = (self.store.clone(), self.path.clone());
            let data = PutPayload::from(std::mem::take(&mut self.buf));
            return run(async move { store.put(&path, data).await })
                .map(|_| ())
                .map_err(s3_error);
        };
        let mut res = Ok(());
        if !self.buf.is_empty() {
            let data = std::mem::take(&mut self.buf);
            self.parts
                .push(runtime().spawn(upload.put_part(PutPayload::from(data))));
        }
        for h in std::mem::take(&mut self.parts) {
            if let Err(e) = wait(h).map_err(s3_error)
                && res.is_ok()
            {
                res = Err(e);
            }
        }
        if res.is_ok() {
            res = run(async move {
                let r = upload.complete().await;
                if r.is_err() {
                    let _ = upload.abort().await;
                }
                r
            })
            .map(|_| ())
            .map_err(s3_error);
        } else {
            run(async move { upload.abort().await }).ok();
        }
        res
    }

    /// Abandons the write: waits for the parts in flight and aborts the
    /// upload, so S3 keeps none of them.
    fn abandon(&mut self) {
        for h in std::mem::take(&mut self.parts) {
            let _ = wait(h);
        }
        if let Some(mut upload) = self.upload.take() {
            let _ = run(async move { upload.abort().await });
        }
        self.buf.clear();
    }
}

impl Write for S3Writer {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = b.len().min(PART_SIZE - self.buf.len());
        self.buf.extend_from_slice(&b[..n]);
        if self.buf.len() >= PART_SIZE {
            self.send_part()
                .map_err(|e| io::Error::other(format!("{}: {}", self.uri, e.message())))?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Writer for S3Writer {
    fn close(mut self: Box<Self>) -> Result<()> {
        let r = self.finish();
        if r.is_err() {
            self.abandon();
        }
        r
    }
}

impl Drop for S3Writer {
    fn drop(&mut self) {
        self.abandon();
    }
}
