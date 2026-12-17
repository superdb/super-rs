//! Listening and serving (Go's `pkg/httpd`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::Core;
use crate::logger::Logger;

/// How long shutdown waits for requests to end before closing their
/// connections (Go's `httpd.ShutdownTimeout`).  Requests end sooner,
/// since shutdown cancels their contexts first; this bounds a client that
/// holds a connection open.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// A listening server (Go's `httpd.Server`).
pub struct Server {
    listener: tokio::net::TcpListener,
    addr: SocketAddr,
    logger: Logger,
}

impl Server {
    /// Go's `Start`: listens on `addr` (Go's `[host]:port`, so ":9867"
    /// listens on every address).
    pub async fn bind(addr: &str, logger: Logger) -> std::io::Result<Server> {
        let listener = match addr.strip_prefix(':') {
            // Go listens on both IPv6 and IPv4 for an empty host.
            Some(port) => match tokio::net::TcpListener::bind(format!("[::]:{port}")).await {
                Ok(l) => Ok(l),
                Err(_) => tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await,
            },
            // Go listens on a host name's first IPv4 address if it has
            // one (e.g., 127.0.0.1 for localhost), else its first.
            None => {
                let addrs: Vec<SocketAddr> = tokio::net::lookup_host(addr).await?.collect();
                let addr = addrs
                    .iter()
                    .find(|a| a.is_ipv4())
                    .or(addrs.first())
                    .copied()
                    .ok_or_else(|| std::io::Error::other("no suitable address found"))?;
                tokio::net::TcpListener::bind(addr).await
            }
        }
        .inspect_err(|e| logger.error("Listen error", &[("error", e.to_string().into())]))?;
        let addr = listener.local_addr()?;
        logger.info("Listening", &[("addr", addr.to_string().into())]);
        Ok(Server {
            listener,
            addr,
            logger,
        })
    }

    /// The address listened on (Go's `Addr`).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Serves `core` until `shutdown` resolves, then shuts down: cancels
    /// the requests in progress ([`Core::shutdown`]), stops accepting,
    /// waits for the requests to end (closing any connection still open
    /// after [`SHUTDOWN_TIMEOUT`]), and waits for every lake operation and
    /// query thread to finish, so that writes in progress have finished
    /// or rolled back.
    pub async fn serve(
        self,
        core: Arc<Core>,
        shutdown: impl std::future::Future<Output = String> + Send + 'static,
    ) -> std::io::Result<()> {
        let (reason_tx, reason_rx) = tokio::sync::oneshot::channel::<String>();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let c = core.clone();
        let logger = self.logger.clone();
        tokio::spawn(async move {
            let reason = shutdown.await;
            logger.info("Shutting down", &[("reason", reason.clone().into())]);
            c.shutdown();
            let _ = stop_tx.send(true);
            let _ = reason_tx.send(reason);
        });
        let router = crate::router::router(core.clone());
        let graceful = hyper_util::server::graceful::GracefulShutdown::new();
        // The connections' tasks, closed at the shutdown deadline.
        let mut conns = tokio::task::JoinSet::new();
        let mut stop = stop_rx.clone();
        // Accepts connections until shutdown.
        loop {
            let (stream, remote) = tokio::select! {
                res = self.listener.accept() => match res {
                    Ok(conn) => conn,
                    Err(e) => {
                        // Like Go's Serve, which retries temporary errors
                        // (e.g., too many open files) after a pause.
                        self.logger.debug("Accept error", &[("error", e.to_string().into())]);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        continue;
                    }
                },
                _ = stop.wait_for(|v| *v) => break,
            };
            let router = router.clone();
            let svc = hyper::service::service_fn(move |req: hyper::Request<_>| {
                // Go's net/http rejects a request whose path has a bad
                // escape before any handler sees it.
                if !valid_escapes(req.uri().path()) {
                    return futures_util::future::Either::Left(std::future::ready(Ok(
                        bad_request(),
                    )));
                }
                let unread = Arc::new(Unread::default());
                let mut req = req.map(|b| DrainBody::new(b, unread.clone()));
                req.extensions_mut()
                    .insert(axum::extract::ConnectInfo(remote));
                let res = tower_service::Service::call(&mut router.clone(), req);
                futures_util::future::Either::Right(async move {
                    let mut res = res.await?;
                    // Go's net/http, as it writes the response header:
                    // discards what's left of the request body (up to
                    // MAX_DRAIN), or else closes the connection after the
                    // response.
                    if !unread.finish().await {
                        res.headers_mut().insert(
                            hyper::header::CONNECTION,
                            hyper::header::HeaderValue::from_static("close"),
                        );
                    }
                    Ok::<_, std::convert::Infallible>(sort_headers(res))
                })
            });
            // Go writes header names in canonical form (e.g.,
            // "Content-Type"), which scripts grep for.
            let conn = hyper::server::conn::http1::Builder::new()
                .title_case_headers(true)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), svc);
            let conn = graceful.watch(conn);
            let logger = self.logger.clone();
            while conns.try_join_next().is_some() {}
            conns.spawn(async move {
                if let Err(e) = conn.await {
                    logger.debug("Connection error", &[("error", e.to_string().into())]);
                }
            });
        }
        drop(self.listener);
        let res: std::io::Result<()> = tokio::select! {
            _ = graceful.shutdown() => Ok(()),
            _ = tokio::time::sleep(SHUTDOWN_TIMEOUT) => {
                self.logger.warn(
                    "Server shutdown deadline exceeded",
                    &[("duration", SHUTDOWN_TIMEOUT.into())],
                );
                // Closes the connections still open (Go's Server.Close),
                // which ends the requests reading their bodies.
                conns.abort_all();
                while conns.join_next().await.is_some() {}
                Ok(())
            }
        };
        drop(reason_rx);
        // Every lake write runs on a thread of its own; wait for them,
        // since a write canceled at shutdown cleans up before it returns.
        let c = core.clone();
        let _ = tokio::task::spawn_blocking(move || c.wait_jobs()).await;
        // zap leaves out a nil error's field.
        match &res {
            Ok(()) => self.logger.info("Closed", &[]),
            Err(e) => self
                .logger
                .info("Closed", &[("error", e.to_string().into())]),
        }
        res
    }
}

/// Sorts a response's headers by name, the order Go's net/http writes
/// them in (with a sniffed Content-Type last).
fn sort_headers<B>(mut res: hyper::Response<B>) -> hyper::Response<B> {
    let sniffed = res
        .extensions()
        .get::<crate::router::SniffedContentType>()
        .is_some();
    let headers = std::mem::take(res.headers_mut());
    let mut sorted: Vec<_> = headers.into_iter().collect();
    // into_iter yields a name only with the first of its values.
    let mut name = None;
    let mut entries = Vec::with_capacity(sorted.len());
    for (k, v) in sorted.drain(..) {
        if let Some(k) = k {
            name = Some(k);
        }
        entries.push((name.clone().expect("first entry has a name"), v));
    }
    // Go writes the headers it adds itself (a sniffed Content-Type,
    // Connection) after the handler's.
    entries.sort_by_key(|(k, _)| {
        (
            (sniffed && k == hyper::header::CONTENT_TYPE) || k == hyper::header::CONNECTION,
            k.as_str().to_owned(),
        )
    });
    let h = res.headers_mut();
    for (k, v) in entries {
        h.append(k, v);
    }
    res
}

/// Whether every `%` in `path` starts an escape of two hex digits (Go's
/// `url.ParseRequestURI` fails otherwise).
fn valid_escapes(path: &str) -> bool {
    let b = path.as_bytes();
    let hex = |i: usize| b.get(i).is_some_and(u8::is_ascii_hexdigit);
    (0..b.len()).all(|i| b[i] != b'%' || (hex(i + 1) && hex(i + 2)))
}

/// Go's net/http's answer to a request it can't parse.
fn bad_request() -> axum::response::Response {
    let mut res = axum::response::Response::new(axum::body::Body::from("400 Bad Request"));
    *res.status_mut() = hyper::StatusCode::BAD_REQUEST;
    let h = res.headers_mut();
    h.insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(
        hyper::header::CONNECTION,
        hyper::header::HeaderValue::from_static("close"),
    );
    res
}

/// The most of a request body left unread that the server reads and
/// discards so the connection can serve another request (Go's
/// net/http `maxPostHandlerReadBytes`).
const MAX_DRAIN: usize = 256 << 10;

/// A request body the handler dropped unread, handed back for the server
/// to drain (see [`Unread::finish`]).
#[derive(Default)]
struct Unread {
    state: std::sync::Mutex<UnreadState>,
}

#[derive(Default)]
struct UnreadState {
    /// The body, if the handler dropped it unread.
    body: Option<hyper::body::Incoming>,
    /// The response has gone, so a body dropped from now on is drained
    /// where it's dropped.
    responded: bool,
}

impl Unread {
    /// Go's net/http's handling of an unread request body when the
    /// response header is written: discards what's left if it's at most
    /// [`MAX_DRAIN`] bytes, and returns whether the connection can serve
    /// another request (if not, the response says `Connection: close`).
    /// A body the handler still holds (e.g., while its response streams)
    /// is drained when it's dropped.
    async fn finish(&self) -> bool {
        let body = {
            let mut st = self.state.lock().unwrap();
            st.responded = true;
            st.body.take()
        };
        match body {
            Some(body) => drain(body).await,
            None => true,
        }
    }
}

/// Reads and discards what's left of `body`, unless it's known to be
/// more than [`MAX_DRAIN`] bytes, and returns whether all of it was read.
/// Like Go, a body with more than that left isn't read further (a
/// chunked one is read up to the limit).
async fn drain(mut body: hyper::body::Incoming) -> bool {
    if http_body::Body::size_hint(&body).lower() > MAX_DRAIN as u64 {
        return false;
    }
    let mut n = 0;
    loop {
        if http_body::Body::is_end_stream(&body) {
            return true;
        }
        let frame = std::future::poll_fn(|cx| {
            http_body::Body::poll_frame(std::pin::Pin::new(&mut body), cx)
        })
        .await;
        match frame {
            Some(Ok(f)) => {
                n += f.data_ref().map_or(0, |d| d.len());
                if n > MAX_DRAIN {
                    return false;
                }
            }
            Some(Err(_)) => return false,
            None => return true,
        }
    }
}

/// A request body that, dropped unread, goes to the server to drain (see
/// [`Unread`]), as Go's server drains it after a handler returns.  hyper
/// closes a connection whose request body wasn't read to its end, and
/// Go's client sends a body (an empty BSUP stream) even with a GET, so
/// without this every request would end its connection, and a client
/// reusing the connection meanwhile would get a broken pipe.
struct DrainBody {
    inner: Option<hyper::body::Incoming>,
    done: bool,
    unread: Arc<Unread>,
}

impl DrainBody {
    fn new(inner: hyper::body::Incoming, unread: Arc<Unread>) -> DrainBody {
        DrainBody {
            inner: Some(inner),
            done: false,
            unread,
        }
    }
}

impl http_body::Body for DrainBody {
    type Data = hyper::body::Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let Some(inner) = self.inner.as_mut() else {
            return std::task::Poll::Ready(None);
        };
        let res = std::pin::Pin::new(inner).poll_frame(cx);
        if let std::task::Poll::Ready(None | Some(Err(_))) = res {
            self.done = true;
        }
        res
    }

    fn is_end_stream(&self) -> bool {
        self.done || self.inner.as_ref().is_none_or(|b| b.is_end_stream())
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner
            .as_ref()
            .map(|b| b.size_hint())
            .unwrap_or_else(|| http_body::SizeHint::with_exact(0))
    }
}

impl Drop for DrainBody {
    fn drop(&mut self) {
        let Some(body) = self.inner.take() else {
            return;
        };
        if self.done || http_body::Body::is_end_stream(&body) {
            return;
        }
        let mut st = self.unread.state.lock().unwrap();
        if !st.responded {
            st.body = Some(body);
            return;
        }
        drop(st);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(drain(body));
        }
    }
}
