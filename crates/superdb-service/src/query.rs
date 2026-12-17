//! Queries (Go's `handleQuery` and `handleQueryStatus`).
//!
//! A query compiles and runs on a thread of its own, which pulls its
//! results and hands them to a second thread that writes them, with a
//! progress report every second (Go's goroutine and select loop).  The
//! written bytes reach the response through a channel.  An error before
//! the query starts is an error response; one after is a `QueryError`
//! control message in the results (with `ctrl=true`) and is kept for
//! `/query/status/{id}`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use superdb_client::api;
use superdb_client::queryio;
use superdb_compiler::compiler as comp;
use superdb_compiler::parser::AST;
use superdb_db::compiler::Query;
use superdb_db::database::Progress;
use superdb_runtime::context::Context;
use superdb_vector::{Any, unlabel};

use crate::Core;
use crate::body::ChanWriter;
use crate::handlers::{parse, tri};
use crate::request::{Request, Writer};
use crate::srverr::{Error, Kind};

/// How often a running query reports its progress (Go's
/// `queryStatsInterval`).
const STATS_INTERVAL: Duration = Duration::from_secs(1);

/// How long a query's status stays after it ends, for late requests of
/// it (Go's ten seconds).
const STATUS_LINGER: Duration = Duration::from_secs(10);

/// A query's status (Go's `queryStatus`): done, and its error if it
/// failed after it started.
pub(crate) struct QueryStatus {
    done: tokio::sync::watch::Sender<bool>,
    error: Mutex<String>,
}

impl Core {
    /// Go's `newQueryStatus`.
    fn new_query_status(self: &Arc<Core>, id: &str) -> Arc<QueryStatus> {
        let q = Arc::new(QueryStatus {
            done: tokio::sync::watch::channel(false).0,
            error: Mutex::new(String::new()),
        });
        self.running_queries
            .lock()
            .unwrap()
            .insert(id.to_string(), q.clone());
        q
    }

    /// Go's `queryStatus.Done`: marks the query done and forgets it a
    /// little later.
    fn query_done(self: &Arc<Core>, id: &str, q: &QueryStatus, rt: &tokio::runtime::Handle) {
        q.done.send_replace(true);
        let (c, id) = (self.clone(), id.to_string());
        rt.spawn(async move {
            tokio::time::sleep(STATUS_LINGER).await;
            c.running_queries.lock().unwrap().remove(&id);
        });
    }
}

pub(crate) async fn handle_query_status(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let id = tri!(r.string_from_path(&w, "requestID"));
    let q = c.running_queries.lock().unwrap().get(&id).cloned();
    let Some(q) = q else {
        return w.error(Error::invalid("query not found"));
    };
    let mut rx = q.done.subscribe();
    let _ = rx.wait_for(|done| *done).await;
    let error = q.error.lock().unwrap().clone();
    w.respond(StatusCode::OK, &api::QueryError { error })
}

/// What the query's thread says before the results.
enum Start {
    /// The query failed before it started.
    Failed(Error),
    /// The query started.
    Started,
}

pub(crate) async fn handle_query(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::QueryRequest = tri!(r.unmarshal(&w).await);
    r.logger
        .debug("Running Query", &[("query", req.query.clone().into())]);
    let ctrl = tri!(r.bool_from_query(&w, "ctrl"));
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    let (body_tx, mut body_rx) = tokio::sync::mpsc::channel::<Bytes>(8);
    let rt = tokio::runtime::Handle::current();
    let (cc, ww, id) = (c.clone(), w.clone(), r.id.clone());
    c.spawn_job("super-query", move || {
        run_query(&cc, &ww, &id, req, ctrl, start_tx, body_tx, &rt);
    });
    match start_rx.await {
        Ok(Start::Started) => {}
        Ok(Start::Failed(e)) => return w.error(e),
        Err(_) => {
            crate::router::log_panic(&c.logger, &r.id);
            return w.empty(StatusCode::OK);
        }
    }
    // Go sets the Content-Type when the results are first written, so a
    // query that writes nothing has none.
    let first = body_rx.recv().await;
    let mut res = match first {
        None => w.empty(StatusCode::OK),
        Some(first) => {
            // The stream holds the request's context, so a client that
            // goes away cancels the query.
            let ctx = w.ctx.clone();
            let rest = futures_util::stream::unfold((body_rx, ctx), |(mut rx, ctx)| async move {
                rx.recv()
                    .await
                    .map(|b| (Ok::<_, std::io::Error>(b), (rx, ctx)))
            });
            let stream = futures_util::StreamExt::chain(
                futures_util::stream::once(async move { Ok(first) }),
                rest,
            );
            let mut res = w.response(StatusCode::OK, Body::from_stream(stream));
            if let Ok(t) = api::format_to_media_type(&w.format) {
                res.headers_mut()
                    .insert("content-type", HeaderValue::from_static(t));
            }
            res
        }
    };
    // The caller's headers; the status is always OK once a query starts.
    *res.status_mut() = StatusCode::OK;
    res
}

/// Compiles `ast` as Go's `runtime.CompileQueryForDB`: a script runs as
/// one (its statements compile as they run); any other query is
/// analyzed, optimized and built here, so that its compilation errors
/// stay a list (for the response's `compilation_errors`).
fn compile(c: &Core, rctx: &Arc<Context>, ast: &AST) -> Result<Box<dyn Query>, Error> {
    if ast.script().is_some() {
        return c.compiler().new_query(rctx, ast, 0).map_err(Error::from);
    }
    let env = c.compiler.env().compiler_env();
    let mut main = comp::analyze(ast, &env, false).map_err(|list| {
        // Go's "query text is missing" is a plain error, not a list.
        if list.0.len() == 1 && list.0[0].pos < 0 {
            Error::other(list.to_string())
        } else {
            Error::from(list)
        }
    })?;
    comp::optimize(&mut main, &env, superdb_db::exec::default_parallelism())
        .map_err(Error::other)?;
    Ok(Box::new(c.compiler.build(rctx, &main)?))
}

/// Why the writer stopped.
enum Msg {
    Vec(Any),
    End(Progress),
    Err(String),
}

#[allow(clippy::too_many_arguments)]
fn run_query(
    c: &Arc<Core>,
    w: &Writer,
    id: &str,
    req: api::QueryRequest,
    ctrl: bool,
    start: tokio::sync::oneshot::Sender<Start>,
    body: tokio::sync::mpsc::Sender<Bytes>,
    rt: &tokio::runtime::Handle,
) {
    let rctx = w.rctx().clone();
    let (q, mut writer) = match prepare(c, w, &rctx, req, ctrl, body) {
        Ok(ready) => ready,
        Err(e) => {
            let _ = start.send(Start::Failed(e.with_kind(Kind::Invalid)));
            return;
        }
    };
    let status = c.new_query_status(id);
    let _ = start.send(Start::Started);
    if let Err(e) = stream(&w.logger, &rctx, q, &mut writer) {
        writer.write_error(&e);
        *status.error.lock().unwrap() = e;
    }
    c.query_done(id, &status, rt);
    let _ = writer.close();
}

/// Parses and compiles the query and makes the writer of its results.
fn prepare(
    c: &Core,
    w: &Writer,
    rctx: &Arc<Context>,
    req: api::QueryRequest,
    ctrl: bool,
    body: tokio::sync::mpsc::Sender<Bytes>,
) -> Result<(Box<dyn Query>, queryio::Writer<'static>), Error> {
    let mut ast = parse(&req.query)?;
    if let Some(args) = &req.args {
        ast.bind_args(args);
    }
    let q = compile(c, rctx, &ast)?;
    let writer = queryio::Writer::new(&rctx.sctx, ChanWriter::new(body), &w.format, ctrl)
        .map_err(|e| Error::other(e.to_string()))?;
    Ok((q, writer))
}

/// Pulls the query's results on a thread of their own and writes them
/// as they come, with a progress report every [`STATS_INTERVAL`] (Go's
/// goroutine and select loop).  Returns the error that ended the query,
/// if any, which the caller reports.
fn stream(
    logger: &crate::Logger,
    rctx: &Arc<Context>,
    mut q: Box<dyn Query>,
    writer: &mut queryio::Writer<'static>,
) -> Result<(), String> {
    let (tx, rx) = crossbeam_channel::bounded::<Msg>(0);
    let puller = std::thread::Builder::new()
        .name("super-query-pull".into())
        .stack_size(crate::STACK_SIZE)
        .spawn(move || {
            loop {
                let msg = match q.pull(false) {
                    Ok(Some(vec)) => Msg::Vec(vec),
                    Ok(None) => Msg::End(q.progress()),
                    Err(e) => Msg::Err(e.message().to_string()),
                };
                let last = !matches!(msg, Msg::Vec(_));
                if tx.send(msg).is_err() {
                    // The writer stopped: stop the query.
                    let _ = q.pull(true);
                    return;
                }
                if last {
                    return;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let warn = |what: &str, e: &superdb_sio::Error| {
        logger.warn(what, &[("error", e.to_string().into())]);
        e.to_string()
    };
    let ticker = crossbeam_channel::tick(STATS_INTERVAL);
    let res = loop {
        crossbeam_channel::select! {
            recv(ticker) -> _ => {
                // A query's progress can't be read while it's pulled, and
                // the runtime meters nothing yet anyway (see
                // superdb_db::exec::RunningQuery::progress).
                if let Err(e) = writer.write_progress(&Progress::default()) {
                    break Err(warn("Error writing progress to client", &e));
                }
            }
            recv(rx) -> msg => match msg {
                Ok(Msg::Vec(vec)) => {
                    if matches!(vec, Any::Control(_)) {
                        continue;
                    }
                    let (inner, label) = unlabel(&vec);
                    let Some(inner) = inner else {
                        // A label without a vector ends its channel.
                        if let Err(e) = writer.write_channel_end(label) {
                            break Err(warn("Error writing channel end to client", &e));
                        }
                        continue;
                    };
                    if let Err(e) = writer.push(label, inner) {
                        break Err(warn("Error writing data to client", &e));
                    }
                }
                Ok(Msg::End(progress)) => {
                    break writer
                        .write_progress(&progress)
                        .map_err(|e| warn("Error writing progress to client", &e));
                }
                Ok(Msg::Err(e)) => {
                    logger.warn("Error from query", &[("error", e.clone().into())]);
                    break Err(e);
                }
                Err(_) => break Ok(()),
            },
        }
    };
    // Stop the puller if it's still running: dropping the receiver fails
    // its next send, and canceling the context ends a pull in progress.
    drop(rx);
    if !puller.is_finished() {
        rctx.cancel();
    }
    let _ = puller.join();
    res
}
