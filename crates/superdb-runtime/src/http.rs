//! HTTP requests for inputs (Go's `storage.HTTPEngine.Get` and the
//! request of `exec.Environment.OpenHTTP`), sent as Go's
//! `http.DefaultClient` sends them.
//!
//! ureq sends each request; redirects are followed here, with Go's
//! client's rules (`redirectBehavior` and `makeHeadersCopier`):
//!
//! * After a 301, 302 or 303, the next request is a GET (a HEAD stays a
//!   HEAD) without the body or the headers that describe it.  After a 307
//!   or 308, it has the same method and body.  A body dropped once isn't
//!   sent again.
//! * The headers of the first request go with every request, except that
//!   the sensitive ones (`Authorization`, `Cookie`, ...) are dropped once
//!   a redirect goes to a host that isn't the first one or a subdomain of
//!   it.  Each request after a redirect has a `Referer`, the URL of the
//!   request before it (unless that was HTTPS and this one isn't, or the
//!   caller gave one).
//! * A redirect without a Location is the response.  At most 10 requests
//!   are sent: Go's "stopped after 10 redirects".
//!
//! Errors read as Go's `url.Error` (`Get "http://h/x": ...`), with the
//! cause in ureq's words except for a system error, which is in Go's
//! (e.g., "connection refused"; Go says "dial tcp 127.0.0.1:1: connect:
//! connection refused").

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};

use superdb_sio::httpopts::Headers;
use superdb_sio::uri::Url;
use ureq::http;

/// The most requests Go's client sends for one request, following
/// redirects (its `defaultCheckRedirect`).
const MAX_REQUESTS: usize = 10;

/// A request to send.
pub struct Request<'a> {
    pub url: &'a str,
    /// The method, GET if empty (as Go's).
    pub method: &'a str,
    /// The headers, by name as given.
    pub headers: Option<&'a Headers>,
    /// The body, if any.
    pub body: Option<&'a [u8]>,
}

/// A response: its status and the reader of its body.
pub struct Response {
    pub status: u16,
    /// Go's `Response.Status`, e.g., "404 Not Found".  (Go has the reason
    /// phrase the server sent, which ureq doesn't keep, so this is the
    /// standard one.)
    pub status_text: String,
    pub body: Box<dyn Read + Send>,
}

mod proxy;

/// The client of requests through `proxy` (or none), shared by them so
/// they share its connections (as Go's `http.DefaultClient` does).
fn agent(proxy: Option<String>) -> Result<ureq::Agent, String> {
    static AGENTS: OnceLock<Mutex<HashMap<Option<String>, ureq::Agent>>> = OnceLock::new();
    let mut agents = AGENTS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(a) = agents.get(&proxy) {
        return Ok(a.clone());
    }
    let p = match &proxy {
        Some(p) => Some(ureq::Proxy::new(p).map_err(|e| e.to_string())?),
        None => None,
    };
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        // Redirects are followed by send, with Go's rules.
        .max_redirects(0)
        // Go sends no Accept header.
        .accept("")
        // Go sends any method that's a token.
        .allow_non_standard_methods(true)
        // Go's choice of proxy (see proxy.rs), not ureq's.
        .proxy(p)
        .build()
        .new_agent();
    agents.insert(proxy, agent.clone());
    Ok(agent)
}

/// Go's `storage.HTTPEngine.Get`: the body of a GET of `url`, which must
/// respond with status 200.  The error of any other status is its status
/// text (e.g., "404 Not Found").
pub fn get(url: &str) -> Result<Box<dyn Read + Send>, String> {
    let resp = send(&Request {
        url,
        method: "GET",
        headers: None,
        body: None,
    })?;
    if resp.status != 200 {
        return Err(resp.status_text);
    }
    Ok(resp.body)
}

/// Sends `req`, following redirects, and returns the response (Go's
/// `http.NewRequest` and `http.DefaultClient.Do`).
pub fn send(req: &Request) -> Result<Response, String> {
    let method = if req.method.is_empty() {
        "GET"
    } else {
        req.method
    };
    let op = url_error_op(method);
    let method = http::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("net/http: invalid method {}", go_quote(method)))?;
    let first = Url::parse(req.url)?;
    let empty = Headers::new();
    let headers = req.headers.unwrap_or(&empty);
    let explicit_referer = header_value(headers, "Referer");
    let mut url = first.clone();
    let mut method = method;
    let mut body = req.body;
    let mut strip_sensitive = false;
    let mut strip_body_headers = false;
    let mut referer: Option<String> = None;
    let mut requests = 0;
    loop {
        let uerr = |e: String| format!("{op} {}: {e}", go_quote(&url.strip_password()));
        check_url(&url).map_err(uerr)?;
        check_headers(headers).map_err(uerr)?;
        let target = format!(
            "{}://{}{}",
            url.scheme(),
            host_port(&url),
            url.request_uri()
        );
        let mut b = http::Request::builder()
            .method(method.clone())
            .uri(target.as_str());
        if let Some((user, password)) = url.userinfo()
            && header_value(headers, "Authorization").is_none()
        {
            let mut cred = user.to_vec();
            cred.push(b':');
            cred.extend_from_slice(password.unwrap_or_default());
            b = b.header("Authorization", format!("Basic {}", base64(&cred)));
        }
        for (name, values) in headers {
            if is_excluded(name)
                || (strip_sensitive && is_sensitive(name))
                || (strip_body_headers && is_body_header(name))
            {
                continue;
            }
            for v in values {
                b = b.header(name.as_str(), v.as_str());
            }
        }
        if let Some(r) = &referer
            && explicit_referer.is_none()
        {
            b = b.header("Referer", r.as_str());
        }
        requests += 1;
        let body_bytes = match body {
            Some(b) if !b.is_empty() => Some(b),
            // Go sends "Content-Length: 0" with a POST, PUT or PATCH
            // without a body.
            _ if matches!(method.as_str(), "POST" | "PUT" | "PATCH") => Some(&[][..]),
            _ => None,
        };
        let hp = host_port(&url);
        let (host, port) = split_host(&hp);
        let agent = proxy::proxy_for(url.scheme(), host, port)
            .and_then(agent)
            .map_err(uerr)?;
        let result = match body_bytes {
            Some(bytes) => b
                .body(bytes)
                .map_err(|e| e.to_string())
                .and_then(|r| agent.run(r).map_err(request_error)),
            None => b
                .body(())
                .map_err(|e| e.to_string())
                .and_then(|r| agent.run(r).map_err(request_error)),
        };
        let resp = result.map_err(uerr)?;
        let (redirect_method, include_body) = match resp.status().as_u16() {
            301..=303 => {
                let m = if method == http::Method::GET || method == http::Method::HEAD {
                    method.clone()
                } else {
                    http::Method::GET
                };
                (Some(m), false)
            }
            307 | 308 => (Some(method.clone()), true),
            _ => (None, true),
        };
        let location = resp
            .headers()
            .get(http::header::LOCATION)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .filter(|l| !l.is_empty());
        let (Some(redirect_method), Some(location)) = (redirect_method, location) else {
            return Ok(response(resp));
        };
        let next = resolve(&url, &location).map_err(|e| {
            uerr(format!(
                "failed to parse Location header {}: {e}",
                go_quote(&location)
            ))
        })?;
        if requests >= MAX_REQUESTS {
            return Err(format!(
                "{op} {}: stopped after {MAX_REQUESTS} redirects",
                go_quote(&location)
            ));
        }
        if !include_body {
            body = None;
            strip_body_headers = true;
        }
        if !strip_sensitive
            && host_port(&first) != host_port(&next)
            && !is_domain_or_subdomain(&hostname(&next), &hostname(&first))
        {
            strip_sensitive = true;
        }
        referer = referer_for(&url, &next);
        method = redirect_method;
        url = next;
    }
}

fn response(resp: http::Response<ureq::Body>) -> Response {
    let status = resp.status();
    let status_text = match status.canonical_reason() {
        Some(r) => format!("{} {r}", status.as_u16()),
        None => status.as_u16().to_string(),
    };
    Response {
        status: status.as_u16(),
        status_text,
        body: Box::new(resp.into_body().into_reader()),
    }
}

/// Go's transport's checks of a request's URL.
fn check_url(url: &Url) -> Result<(), String> {
    match url.scheme() {
        "http" | "https" => {}
        s => return Err(format!("unsupported protocol scheme {}", go_quote(s))),
    }
    if url.host().is_empty() {
        return Err("http: no Host in request URL".into());
    }
    Ok(())
}

/// The cause of a request that failed, in Go's words for a system error.
fn request_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Io(e) if e.raw_os_error().is_some() => superdb_sio::goerr::errno_text(&e),
        e => e.to_string(),
    }
}

/// Go's `urlErrorOp`: "Get", "Post", ...
fn url_error_op(method: &str) -> String {
    let mut c = method.chars();
    match c.next() {
        Some(f) => f.to_string() + &c.as_str().to_ascii_lowercase(),
        None => "Get".into(),
    }
}

/// Go's `%q` of `s`.
fn go_quote(s: &str) -> String {
    superdb_sio::go_quote(s.as_bytes())
}

/// Checks the names and values of `headers` as Go's transport does.
fn check_headers(headers: &Headers) -> Result<(), String> {
    for (name, values) in headers {
        if is_excluded(name) {
            continue;
        }
        if http::HeaderName::from_bytes(name.as_bytes()).is_err() {
            return Err(format!(
                "net/http: invalid header field name {}",
                go_quote(name)
            ));
        }
        for v in values {
            if http::HeaderValue::from_str(v).is_err() {
                return Err(format!(
                    "net/http: invalid header field value for {}",
                    go_quote(name)
                ));
            }
        }
    }
    Ok(())
}

/// The first value of header `name` in `headers` (by its canonical name,
/// as Go's `Header.Get` looks it up).
fn header_value<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.first())
        .map(String::as_str)
}

/// Headers Go's request writer doesn't send from the header map (its
/// `reqWriteExcludeHeader`, less User-Agent, which it does send).
fn is_excluded(name: &str) -> bool {
    ["Host", "Content-Length", "Transfer-Encoding", "Trailer"]
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h))
}

/// Go's sensitive headers, dropped on a redirect to another domain.
fn is_sensitive(name: &str) -> bool {
    [
        "Authorization",
        "Www-Authenticate",
        "Cookie",
        "Cookie2",
        "Proxy-Authorization",
        "Proxy-Authenticate",
    ]
    .iter()
    .any(|h| name.eq_ignore_ascii_case(h))
}

/// Go's headers of a body, dropped with the body on a redirect.
fn is_body_header(name: &str) -> bool {
    [
        "Content-Encoding",
        "Content-Language",
        "Content-Location",
        "Content-Type",
    ]
    .iter()
    .any(|h| name.eq_ignore_ascii_case(h))
}

fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in b.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &c)| n | (u32::from(c) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(A[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Go's `URL.Parse` of a Location relative to `base`: RFC 3986's
/// reference resolution, on the escaped forms of the parts (as Go's
/// `ResolveReference` resolves the escaped path), then Go's parse of the
/// result.
fn resolve(base: &Url, loc: &str) -> Result<Url, String> {
    // Go parses the location before it resolves it, so an error quotes
    // the location.
    let unwrap = |e: String| match e.split_once("\": ") {
        Some((_, e)) => format!("parse {}: {e}", go_quote(loc)),
        None => e,
    };
    let loc_no_frag = loc.split('#').next().unwrap_or("");
    if has_scheme(loc) {
        let u = Url::parse(loc).map_err(unwrap)?;
        let path = remove_dot_segments(&u.escaped_path());
        if !loc_no_frag.contains("://") {
            return Ok(u);
        }
        let q = query_part(&u);
        return Url::parse(&format!("{}://{}{path}{q}", u.scheme(), authority(&u))).map_err(unwrap);
    }
    if let Some(rest) = loc_no_frag.strip_prefix("//") {
        return resolve(base, &format!("{}://{rest}", base.scheme()));
    }
    let (path, query) = match loc_no_frag.find('?') {
        Some(i) => (&loc_no_frag[..i], loc_no_frag[i..].to_string()),
        None => (loc_no_frag, String::new()),
    };
    let base_path = base.escaped_path();
    let (path, query) = if path.is_empty() {
        let q = if query.is_empty() {
            query_part(base)
        } else {
            query
        };
        (
            if base_path.is_empty() {
                "/".to_string()
            } else {
                base_path
            },
            q,
        )
    } else if path.starts_with('/') {
        (remove_dot_segments(path), query)
    } else {
        let dir = match base_path.rfind('/') {
            Some(i) => &base_path[..=i],
            None => "/",
        };
        (remove_dot_segments(&format!("{dir}{path}")), query)
    };
    Url::parse(&format!(
        "{}://{}{path}{query}",
        base.scheme(),
        authority(base)
    ))
    .map_err(unwrap)
}

/// The '?' and query of `u`, if it has one.
fn query_part(u: &Url) -> String {
    let r = u.request_uri();
    match r.find('?') {
        Some(i) => r[i..].to_string(),
        None => String::new(),
    }
}

/// The user information and host of `u`, escaped as Go prints them.
fn authority(u: &Url) -> String {
    let s = u.to_string();
    let rest = s.split_once("://").map_or("", |(_, r)| r);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..end].to_string()
}

/// Whether `s` starts with a scheme and ':' (Go's `getScheme`).
fn has_scheme(s: &str) -> bool {
    let Some(i) = s.find(':') else {
        return false;
    };
    let scheme = &s.as_bytes()[..i];
    !scheme.is_empty()
        && scheme[0].is_ascii_alphabetic()
        && scheme
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
}

/// RFC 3986's remove_dot_segments (Go's `resolvePath`).
fn remove_dot_segments(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let segs: Vec<&str> = path.split('/').collect();
    for (i, seg) in segs.iter().enumerate() {
        let last = i == segs.len() - 1;
        match *seg {
            "." => {
                if last {
                    out.push("");
                }
            }
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
                if last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let s = out.join("/");
    if s.starts_with('/') {
        s
    } else {
        format!("/{s}")
    }
}

/// The host and port (Go's `URL.Host`), escaped.
fn host_port(u: &Url) -> String {
    let a = authority(u);
    match a.rfind('@') {
        Some(i) => a[i + 1..].to_string(),
        None => a,
    }
}

/// The host (without an IPv6 address's brackets) and port (empty if
/// none) of a host and port.
fn split_host(hp: &str) -> (&str, &str) {
    if let Some(rest) = hp.strip_prefix('[') {
        return match rest.split_once(']') {
            Some((h, p)) => (h, p.strip_prefix(':').unwrap_or("")),
            None => (rest, ""),
        };
    }
    match hp.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => (hp, ""),
    }
}

/// Go's `URL.Hostname`, lowercased: the host without its port or an IPv6
/// address's brackets.
fn hostname(u: &Url) -> String {
    let h = String::from_utf8_lossy(u.host()).into_owned();
    let h = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("").to_string()
    } else {
        h.rsplit_once(':').map_or(h.clone(), |(h, _)| h.to_string())
    };
    h.to_ascii_lowercase()
}

/// Go's `isDomainOrSubdomain`.
fn is_domain_or_subdomain(sub: &str, parent: &str) -> bool {
    if sub == parent {
        return true;
    }
    if sub.contains([':', '%']) {
        return false;
    }
    sub.strip_suffix(parent)
        .is_some_and(|p| p.ends_with('.') && !parent.is_empty())
}

/// Go's `refererForURL`, without an explicit Referer (which the request
/// sends as given instead).
fn referer_for(last: &Url, next: &Url) -> Option<String> {
    if last.scheme() == "https" && next.scheme() == "http" {
        return None;
    }
    Some(last.without_user_and_fragment().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn resolves_locations() {
        let base = u("http://h:1/a/b/c?q=1");
        let r = |loc: &str| resolve(&base, loc).unwrap().to_string();
        assert_eq!(r("d"), "http://h:1/a/b/d");
        assert_eq!(r("../d?x"), "http://h:1/a/d?x");
        assert_eq!(r("/d/./e/../f"), "http://h:1/d/f");
        assert_eq!(r("?z"), "http://h:1/a/b/c?z");
        assert_eq!(r(""), "http://h:1/a/b/c?q=1");
        assert_eq!(r("//g:2/x"), "http://g:2/x");
        assert_eq!(r("https://k/y#frag"), "https://k/y");
        assert_eq!(r("a%20b"), "http://h:1/a/b/a%20b");
        assert_eq!(
            resolve(&base, "x/%zz").unwrap_err(),
            r#"parse "x/%zz": invalid URL escape "%zz""#
        );
    }

    #[test]
    fn domains() {
        assert!(is_domain_or_subdomain("a.b.com", "b.com"));
        assert!(!is_domain_or_subdomain("ab.com", "b.com"));
        assert!(is_domain_or_subdomain("b.com", "b.com"));
        assert_eq!(hostname(&u("http://U:p@[::1]:8/x")), "::1");
        assert_eq!(hostname(&u("http://Host.COM:8/x")), "host.com");
        assert_eq!(host_port(&u("http://U:p@h:8/x")), "h:8");
    }

    #[test]
    fn auth() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        let url = u("http://us%40er:p@h/x#f");
        assert_eq!(url.strip_password(), "http://us%40er:***@h/x#f");
        assert_eq!(url.without_user_and_fragment().to_string(), "http://h/x");
        assert_eq!(url.request_uri(), "/x");
        assert_eq!(u("http://h").request_uri(), "/");
        assert_eq!(u("http://h/a b?c d").request_uri(), "/a%20b?c d");
    }
}
