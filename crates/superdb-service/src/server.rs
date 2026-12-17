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
                let mut req = req.map(DrainBody::new);
                req.extensions_mut()
                    .insert(axum::extract::ConnectInfo(remote));
                let res = tower_service::Service::call(&mut router.clone(), req);
                async move { res.await.map(sort_headers) }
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
    entries.sort_by_key(|(k, _)| {
        (
            sniffed && k == hyper::header::CONTENT_TYPE,
            k.as_str().to_owned(),
        )
    });
    let h = res.headers_mut();
    for (k, v) in entries {
        h.append(k, v);
    }
    res
}

/// The most of a request body left unread that the server reads and
/// discards so the connection can serve another request (Go's
/// net/http `maxPostHandlerReadBytes`).
const MAX_DRAIN: usize = 256 << 10;

/// A request body that, dropped unread, reads and discards what's left
/// of it (up to [`MAX_DRAIN`]), as Go's server does after a handler
/// returns.  hyper closes a connection whose request body wasn't read to
/// its end, and Go's client sends a body (an empty BSUP stream) even with
/// a GET, so without this every request would end its connection, and a
/// client reusing the connection meanwhile would get a broken pipe.
struct DrainBody {
    inner: Option<hyper::body::Incoming>,
    done: bool,
}

impl DrainBody {
    fn new(inner: hyper::body::Incoming) -> DrainBody {
        DrainBody {
            inner: Some(inner),
            done: false,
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
        let Some(mut body) = self.inner.take() else {
            return;
        };
        if self.done || http_body::Body::is_end_stream(&body) {
            return;
        }
        // Like Go, it doesn't wait for more than it would read: the
        // connection closes instead.
        if http_body::Body::size_hint(&body).lower() > MAX_DRAIN as u64 {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let mut n = 0;
                while n <= MAX_DRAIN {
                    let frame = std::future::poll_fn(|cx| {
                        http_body::Body::poll_frame(std::pin::Pin::new(&mut body), cx)
                    })
                    .await;
                    match frame {
                        Some(Ok(f)) => n += f.data_ref().map_or(0, |d| d.len()),
                        _ => return,
                    }
                }
            });
        }
    }
}
