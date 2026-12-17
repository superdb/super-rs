//! `super db serve`: its responses against Go's, Go's CLI against it
//! (with `-attach URL`, the pinned Go CLI's `-db`), and its shutdown on
//! SIGINT and SIGTERM.
//!
//! Each server runs on a temporary lake with a temporary `HOME`, on a
//! random port of 127.0.0.1.  The tests that need Go's `super` take it
//! from `$SUPER` and check nothing without it.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn rust_super() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_super"))
}

fn go_super() -> Option<PathBuf> {
    match std::env::var_os("SUPER") {
        Some(s) => Some(PathBuf::from(s)),
        None => {
            eprintln!("SUPER isn't set: not testing against Go");
            None
        }
    }
}

/// A `super db serve` on a temporary lake, killed when dropped (unless
/// it has exited).
struct Server {
    child: Child,
    port: u16,
    tmp: tempfile::TempDir,
}

impl Server {
    fn start(bin: &Path, flags: &[&str]) -> Server {
        Server::start_in(bin, flags, tempfile::tempdir().unwrap())
    }

    /// Starts a server whose lake, `HOME`, port file and log are in
    /// `tmp` (where an earlier server may have left a lake).
    fn start_in(bin: &Path, flags: &[&str], tmp: tempfile::TempDir) -> Server {
        let _ = std::fs::remove_file(tmp.path().join("port"));
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let portfile = tmp.path().join("port");
        let child = Command::new(bin)
            .args(["db", "serve", "-l=127.0.0.1:0"])
            .arg(format!("-portfile={}", portfile.display()))
            .arg(format!("-log.path={}", tmp.path().join("log").display()))
            .args(flags)
            .arg(tmp.path().join("lake"))
            .env("HOME", &home)
            .env_remove("SUPER_DB")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let port = loop {
            if let Some(p) = std::fs::read_to_string(&portfile)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break p;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "serve didn't start"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        Server { child, port, tmp }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn lake(&self) -> PathBuf {
        self.tmp.path().join("lake")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default()
    }

    /// Sends `sig` and waits for the server to exit, returning its exit
    /// status and standard error.
    fn signal_and_wait(&mut self, sig: i32) -> (std::process::ExitStatus, String) {
        // SAFETY: kill(2) on the child this test started.
        unsafe {
            libc::kill(self.child.id() as i32, sig);
        }
        let status = self.child.wait().unwrap();
        let mut stderr = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            e.read_to_string(&mut stderr).unwrap();
        }
        (status, stderr)
    }

    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
        request(self.port, method, path, headers, body)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A response: its status, its headers (names as written) and its body,
/// unchunked.
#[derive(Debug)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Sends one HTTP/1.1 request on a new connection and reads the whole
/// response.
fn request(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    if !body.is_empty() || method == "POST" || method == "PUT" {
        req += &format!("Content-Length: {}\r\n", body.len());
    }
    req += "\r\n";
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    parse_response(&buf)
}

fn parse_response(buf: &[u8]) -> Response {
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("end of headers");
    let head = std::str::from_utf8(&buf[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.to_string(), v.trim().to_string())
        })
        .collect();
    let mut body = buf[end + 4..].to_vec();
    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v == "chunked");
    if chunked {
        let mut out = Vec::new();
        let mut rest = &body[..];
        loop {
            let i = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let n = usize::from_str_radix(std::str::from_utf8(&rest[..i]).unwrap(), 16).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&rest[i + 2..i + 2 + n]);
            rest = &rest[i + 2 + n + 2..];
        }
        body = out;
    }
    Response {
        status,
        headers,
        body,
    }
}

/// `s` with what differs between runs replaced: UUIDs with `<id>` and
/// RFC 3339 timestamps with `<ts>`.
fn normalize(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let is_uuid = |w: &[u8]| {
        w.len() >= 36
            && w[..36].iter().enumerate().all(|(j, &c)| match j {
                8 | 13 | 18 | 23 => c == b'-',
                _ => c.is_ascii_hexdigit(),
            })
    };
    while i < b.len() {
        if is_uuid(&b[i..]) {
            out += "<id>";
            i += 36;
            continue;
        }
        // A timestamp: dddd-dd-ddTdd:dd:dd, fraction, Z.
        if b.len() - i >= 20
            && b[i..i + 4].iter().all(u8::is_ascii_digit)
            && b[i + 4] == b'-'
            && b[i + 10] == b'T'
        {
            let mut j = i + 19;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'.') {
                j += 1;
            }
            if j < b.len() && b[j] == b'Z' {
                out += "<ts>";
                i = j + 1;
                continue;
            }
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// What the comparison looks at: the status, the headers but those that
/// vary between runs or with how the body was written, and the body,
/// normalized (BSUP bodies are compared as bytes).
fn summary(r: &Response) -> String {
    let mut s = format!("{}\n", r.status);
    for (k, v) in &r.headers {
        match k.to_ascii_lowercase().as_str() {
            "date" | "content-length" | "transfer-encoding" | "x-request-id" | "connection" => {}
            _ => s += &format!("{k}: {}\n", normalize(v)),
        }
    }
    s += "\n";
    match std::str::from_utf8(&r.body) {
        Ok(t) => s += &normalize(t),
        Err(_) => s += &format!("<{} bytes>", r.body.len()),
    }
    s
}

/// A request compared: (method, path, headers, body).
type Req = (
    &'static str,
    &'static str,
    Vec<(&'static str, &'static str)>,
    &'static str,
);

/// The requests compared.
fn comparison_requests() -> Vec<Req> {
    let json = ("Accept", "application/json");
    let sup = ("Accept", "application/x-sup");
    vec![
        // The aux routes and routing.
        ("GET", "/status", vec![], ""),
        ("POST", "/status", vec![], ""),
        ("GET", "/version", vec![], ""),
        ("GET", "/nope", vec![], ""),
        ("GET", "/table//t", vec![], ""),
        ("PATCH", "/table", vec![], ""),
        ("GET", "/auth/method", vec![json], ""),
        ("GET", "/auth/identity", vec![json], ""),
        // Tables and branches.
        ("POST", "/table", vec![sup], "{name:\"t\"}"),
        ("POST", "/table", vec![json], "{name:\"t\"}"),
        ("POST", "/table", vec![json], "{name:\"\"}"),
        ("POST", "/table", vec![json], "garbage"),
        ("GET", "/table", vec![json], ""),
        ("GET", "/table/t", vec![json], ""),
        ("GET", "/table/nope", vec![json], ""),
        ("GET", "/table/t/branch/nope", vec![json], ""),
        (
            "POST",
            "/table/t/branch/main",
            vec![json],
            "{a:1,ts:2020-01-01T00:00:00Z}\n{a:2,ts:2020-01-01T00:00:01Z}",
        ),
        (
            "POST",
            "/table/t/branch/main",
            vec![json, ("Content-Type", "application/x-sup")],
            "{a:",
        ),
        ("POST", "/table/t/branch/main", vec![json], ""),
        (
            "POST",
            "/table/t/branch/main",
            vec![json, ("SuperDB-Commit", "{bad")],
            "{a:3}",
        ),
        (
            "POST",
            "/table/t/branch/main?csv.delim=ab",
            vec![json],
            "a\n1",
        ),
        ("GET", "/table/t/branch/main/stats", vec![sup], ""),
        ("GET", "/table/t/stats", vec![sup], ""),
        ("POST", "/table/t/branch/nope", vec![json], "{a:1}"),
        ("DELETE", "/table/t/branch/nope", vec![json], ""),
        (
            "POST",
            "/table/t/branch/main/delete",
            vec![json],
            "{where:\"a==9\"}",
        ),
        (
            "POST",
            "/table/t/branch/main/delete",
            vec![json],
            "{where:\"count()\"}",
        ),
        ("POST", "/table/t/branch/main/delete", vec![json], "{}"),
        ("POST", "/table/t/revert/main/nope", vec![json], ""),
        ("POST", "/table/t/vacate?ts=bad", vec![json], ""),
        ("POST", "/table/t/vacate", vec![json], ""),
        ("GET", "/table/t/branch/main?dryrun=maybe", vec![json], ""),
        // Queries.
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "text/csv")],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "application/x-ndjson")],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![sup],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query?ctrl=true",
            vec![json],
            "{\"query\":\"from t | cut a | sort a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "application/x-bsup")],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "nope/nope")],
            "{\"query\":\"from t\"}",
        ),
        ("POST", "/query", vec![json], "{\"query\":\"from t | \"}"),
        ("POST", "/query", vec![json], "{\"query\":\"\"}"),
        ("POST", "/query", vec![json], "{\"query\":\"from nope\"}"),
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"from t | yield a/0\"}",
        ),
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"values 1 | where 1/0\"}",
        ),
        ("POST", "/query", vec![json], "garbage"),
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"from t | count()\"}",
        ),
        ("GET", "/query/status/nope", vec![json], ""),
        (
            "POST",
            "/compile",
            vec![json],
            "{\"query\":\"from t | count()\"}",
        ),
        ("POST", "/compile", vec![json], "{\"query\":\"from t |\"}"),
        (
            "POST",
            "/query/describe",
            vec![json],
            "{\"query\":\"from t | count()\"}",
        ),
        // CORS.
        (
            "OPTIONS",
            "/query",
            vec![
                ("Origin", "http://x"),
                ("Access-Control-Request-Method", "post"),
                ("Access-Control-Request-Headers", "content-type,x-foo"),
            ],
            "",
        ),
        (
            "POST",
            "/query",
            vec![("Origin", "http://x"), json],
            "{\"query\":\"values 1\"}",
        ),
        // Rename, then drop.
        ("PUT", "/table/t", vec![json], "{name:\"u\"}"),
        ("DELETE", "/table/u", vec![json], ""),
        ("DELETE", "/table/u", vec![json], ""),
    ]
}

/// Sends the same requests to Go's and Rust's services and compares the
/// responses.  The differences allowed are listed in `allowed`, each
/// with its reason (see port/DIVERGENCES.md).
#[test]
fn responses_like_go() {
    let Some(go) = go_super() else { return };
    let g = Server::start(&go, &[]);
    let r = Server::start(&rust_super(), &[]);
    // Requests ("method path body") whose responses may differ, and why.
    let allowed: &[(&str, &str)] = &[
        ("GET /version ", "the versions differ"),
        // See "service: JSON and timestamp parse error messages" in
        // port/DIVERGENCES.md.
        (
            "POST /table/t/branch/main {a:3}",
            "serde_json's message for the bad SuperDB-Commit JSON isn't encoding/json's",
        ),
        (
            "POST /table/t/vacate?ts=bad ",
            "the timestamp's parse error isn't Go's time.Parse error",
        ),
    ];
    let mut diffs = Vec::new();
    for (method, path, headers, body) in comparison_requests() {
        let gr = g.request(method, path, &headers, body.as_bytes());
        let rr = r.request(method, path, &headers, body.as_bytes());
        let (gs, rs) = (summary(&gr), summary(&rr));
        let key = format!("{method} {path} {body}");
        if gs != rs && !allowed.iter().any(|(k, _)| *k == key) {
            diffs.push(format!(
                "=== {key} {headers:?} {body:?}\n--- go\n{gs}\n--- rust\n{rs}\n"
            ));
        }
    }
    assert!(
        diffs.is_empty(),
        "{} differences:\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

/// The Go CLI commands of `go_cli_like_go`, run with `-attach URL` (the pinned Go CLI's spelling of `-db`): (args,
/// standard input).
const CLI_SCRIPT: &[(&[&str], &str)] = &[
    (&["create", "-orderby", "ts:desc", "logs"], ""),
    (&["create", "-q", "t2"], ""),
    (&["create", "logs"], ""),
    (&["ls"], ""),
    (
        &[
            "load",
            "-use",
            "logs",
            "-user",
            "tester",
            "-message",
            "first load",
            "-",
        ],
        "{ts:2020-01-01T00:00:01Z,x:1}\n{ts:2020-01-01T00:00:02Z,x:2}\n{ts:2020-01-01T00:00:03Z,x:3}\n",
    ),
    (&["load", "-use", "logs", "-"], "{ts:"),
    (&["load", "-use", "nope", "-"], "{x:1}"),
    (&["-s", "-c", "from logs"], ""),
    (&["-s", "-c", "from logs | count()"], ""),
    (&["-s", "-c", "from logs | x/0 == 1"], ""),
    (&["-s", "-c", "from logs |"], ""),
    (&["-s", "-c", "from nope"], ""),
    (&["-f", "json", "-c", "from logs | sort x | cut x"], ""),
    (&["branch", "-use", "logs", "b1"], ""),
    (&["branch", "-use", "logs"], ""),
    (
        &["load", "-use", "logs@b1", "-"],
        "{ts:2020-01-01T00:00:04Z,x:4}\n",
    ),
    (&["merge", "-use", "logs@b1", "main"], ""),
    (&["-s", "-c", "from logs | count()"], ""),
    (&["log", "-use", "logs"], ""),
    (&["delete", "-use", "logs", "-where", "x==1"], ""),
    (&["delete", "-use", "logs", "-where", "count()"], ""),
    (&["-s", "-c", "from logs | sort x | cut x"], ""),
    (&["-s", "-c", "from logs@main:objects | count()"], ""),
    (&["vacuum", "-use", "logs", "-dryrun"], ""),
    (&["rename", "t2", "t3"], ""),
    (&["drop", "-f", "t3"], ""),
    (&["drop", "-f", "t3"], ""),
    (&["branch", "-use", "logs", "-d", "b1"], ""),
    (&["ls"], ""),
];

/// Runs Go's `super db -attach URL` with each command of `CLI_SCRIPT`,
/// returning each command's exit status and output, normalized.
fn run_cli_script(go: &Path, s: &Server) -> Vec<String> {
    let url = s.url();
    CLI_SCRIPT
        .iter()
        .map(|(args, stdin)| {
            let mut child = Command::new(go)
                .args(["db", "-attach", &url])
                .args(*args)
                .env("HOME", s.home())
                .env_remove("SUPER_DB")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            let mut stdout = normalize(&String::from_utf8_lossy(&out.stdout));
            // Go lists tables and branches in map order, which varies.
            if args[0] == "ls" || (args[0] == "branch" && args.len() == 3) {
                let mut lines: Vec<&str> = stdout.lines().collect();
                lines.sort();
                stdout = lines.iter().map(|l| format!("{l}\n")).collect();
            }
            format!(
                "$ super db {}\nexit {}\n{}{}",
                args.join(" "),
                out.status.code().unwrap_or(-1),
                stdout,
                normalize(&String::from_utf8_lossy(&out.stderr)),
            )
        })
        .collect()
}

/// Go's CLI, with `-attach URL` (the pinned Go CLI's spelling of `-db`), does the same against Rust's service as
/// against Go's.
#[test]
fn go_cli_like_go() {
    let Some(go) = go_super() else { return };
    let g = Server::start(&go, &[]);
    let r = Server::start(&rust_super(), &[]);
    let (gout, rout) = (run_cli_script(&go, &g), run_cli_script(&go, &r));
    // Go's vacuum deletes the object branch b1 still holds; Rust's
    // keeps it (see "db vacuum: deletes objects another branch still
    // holds" in port/DIVERGENCES.md).
    let allowed = ["$ super db vacuum -use logs -dryrun\n"];
    let diffs: Vec<String> = gout
        .iter()
        .zip(&rout)
        .filter(|(a, b)| a != b && !allowed.iter().any(|p| a.starts_with(p)))
        .map(|(a, b)| format!("--- go\n{a}--- rust\n{b}"))
        .collect();
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    // Sanity: the script did work.
    assert!(rout.iter().any(|o| o.contains("{x:2}")), "{rout:?}");
}

/// SIGTERM stops an idle server, which exits zero, logging Go's
/// shutdown messages.
#[test]
fn sigterm_stops_idle_server() {
    let mut s = Server::start(&rust_super(), &[]);
    assert_eq!(s.request("GET", "/status", &[], b"").body, b"ok");
    let (status, stderr) = s.signal_and_wait(libc::SIGTERM);
    assert!(status.success(), "{status:?} {stderr}");
    assert_eq!(stderr, "");
    let log = s.log();
    assert!(
        log.contains(r#""msg":"Shutting down","reason":"context closed""#),
        "{log}"
    );
    assert!(log.contains(r#""msg":"Closed""#), "{log}");
}

/// SIGINT during a load (whose objects are already in storage) and with
/// an event stream open: the server ends both, rolls the load back (no
/// commit, no data objects left) and exits zero.
#[test]
fn sigint_rolls_back_inflight_load() {
    let s = Server::start(&rust_super(), &[]);
    let created = s.request(
        "POST",
        "/table",
        &[("Accept", "application/json")],
        b"{name:\"t\",object_cap:10}",
    );
    assert_eq!(created.status, 200, "{created:?}");
    let table_id = {
        let body = String::from_utf8(created.body).unwrap();
        let i = body.find(r#""id":""#).unwrap() + 6;
        body[i..i + 36].to_string()
    };
    let data = s.lake().join(&table_id).join("data");
    // An event stream, which never ends on its own.
    let mut events = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    write!(events, "GET /events HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    // A load whose body is far from done.
    let mut load = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    write!(
        load,
        "POST /table/t/branch/main HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-sup\r\nContent-Length: 100000000\r\n\r\n"
    )
    .unwrap();
    let vals: String = (0..5000).map(|i| format!("{{a:{i}}}\n")).collect();
    load.write_all(vals.as_bytes()).unwrap();
    // Waits for the load to write a data object.
    let start = Instant::now();
    while std::fs::read_dir(&data).map_or(0, |d| d.count()) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the load wrote no object"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut s = s;
    let (status, stderr) = s.signal_and_wait(libc::SIGINT);
    // Shutdown ended the load and the event stream rather than wait out
    // its deadline for them (Go's httpd.ShutdownTimeout).
    assert!(!s.log().contains("deadline exceeded"), "{}", s.log());
    assert!(status.success(), "{status:?} {stderr}");
    assert_eq!(stderr, "");
    // Both connections were ended.
    let mut rest = Vec::new();
    events.read_to_end(&mut rest).unwrap();
    let mut rest = Vec::new();
    let _ = load.read_to_end(&mut rest);
    // Nothing of the load is left.
    let left: Vec<_> = std::fs::read_dir(&data).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    let tmp = std::mem::replace(&mut s.tmp, tempfile::tempdir().unwrap());
    drop(s);
    let s = Server::start_in(&rust_super(), &[], tmp);
    let r = s.request(
        "POST",
        "/query",
        &[("Accept", "application/x-ndjson")],
        br#"{"query":"from t | count()"}"#,
    );
    assert_eq!(r.status, 200);
    assert_eq!(String::from_utf8(r.body).unwrap(), "0\n");
    let r = s.request(
        "GET",
        "/table/t/branch/main",
        &[("Accept", "application/json")],
        b"",
    );
    let body = String::from_utf8(r.body).unwrap();
    assert!(
        body.contains(r#""commit":"00000000-0000-0000-0000-000000000000""#),
        "{body}"
    );
}
