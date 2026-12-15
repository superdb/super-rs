//! What a path names, as Go's `storage.ParseURI` and storage engines see
//! it.
//!
//! Go treats a path as a URI only when the text before its first `:` is
//! exactly (case-sensitively) one of the schemes it knows: `file`,
//! `stdio`, `http`, `https` or `s3`.  Anything else is a bare path, which
//! names a local file by its absolute path, cleaned lexically
//! (`filepath.Abs`), so `nosuch/../a.sup` opens `./a.sup` even though
//! `nosuch` doesn't exist.  The empty path names the empty file path, and
//! "-" is a bare path too: Go maps "-" to "stdio:stdin" only when it
//! looks an input up (see [`input_path`]).
//!
//! A URI is parsed as Go's `url.Parse` parses it.  So `file:///a/b`,
//! `file://host/a/b` and `file:/a/b` have the path `/a/b` (not cleaned,
//! and percent-decoded, possibly into bytes that aren't UTF-8), while
//! `file:rel` and `stdio:stderr` are opaque URIs whose path is empty:
//! Go's file engine then opens "" ("file does not exist"), and its stdio
//! engine reads standard input or writes standard output.
//!
//! A remote URI (`http`, `https` or `s3`) keeps what the storage engines
//! need: its authority (an S3 bucket) and its path (an S3 key), and it
//! prints and joins as Go's `url.URL` does (see [`Remote`]).
//!
//! Go's Windows forms of `ParseURI` and `URI.Filepath` (drive letters and
//! UNC paths) are in [`windows`], as functions of plain strings, so their
//! tests run on every platform.  [`Uri::parse`] doesn't call them yet:
//! the workspace builds only on Unix, and whether Windows paths stay in
//! scope is an open P4 decision (port/P4-PLAN.md, section 6).

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

/// A path, resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Uri {
    /// A local file, by the path to open: absolute and clean for a bare
    /// path, as given (and possibly relative or empty) for a `file:` URI.
    File(PathBuf),
    /// Standard input or output, by Go's URL path, which is empty for an
    /// opaque URI like `stdio:stdin`, and by the URI as written, for
    /// errors (see [`Uri::stdio_input`] and [`Uri::stdio_output`]).
    Stdio { path: String, uri: String },
    /// A remote object: an HTTP or HTTPS URL or an S3 object.
    Remote(Remote),
}

/// A remote URI, as Go's `url.Parse` splits it: the scheme, then either an
/// opaque part (`s3:bucket`) or an authority and a path (`s3://bucket/key`),
/// then a query and a fragment.
///
/// The parts are kept as written (escaped), and the path is decoded on
/// demand ([`Remote::path`]).  That is equivalent to Go's `Path` and
/// `RawPath` pair: [`Remote::escaped_path`] gives what Go's `EscapedPath`
/// does.  The authority (user info, host and port) is printed as written,
/// where Go re-escapes it; the two differ only for user info or hosts with
/// characters that need escaping, which storage URIs don't have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    /// "http", "https" or "s3".
    pub scheme: &'static str,
    /// The opaque part of a URI like `s3:bucket` (no `/` after the colon),
    /// else empty.
    opaque: String,
    /// The authority after `//`, e.g., the bucket of `s3://bucket/key`.
    authority: String,
    /// Whether the URI had a path but no `//` authority (`s3:/x`), which Go
    /// prints without one (its `OmitHost`).
    omit_host: bool,
    /// The path as written (escaped), e.g., `/key`.
    raw_path: String,
    /// The query after `?`, if any, as written.
    query: Option<String>,
    /// The fragment after `#`, as written.
    fragment: String,
}

impl Remote {
    /// Splits the part of a URI after `scheme:`, failing as Go's
    /// `url.Parse` does on a malformed escape in the path.
    fn parse(scheme: &'static str, rest: &str) -> Result<Remote, String> {
        let (rest, fragment) = match rest.split_once('#') {
            Some((r, f)) => (r, f.to_string()),
            None => (rest, String::new()),
        };
        let (rest, query) = match rest.split_once('?') {
            Some((r, q)) => (r, Some(q.to_string())),
            None => (rest, None),
        };
        let mut remote = Remote {
            scheme,
            opaque: String::new(),
            authority: String::new(),
            omit_host: false,
            raw_path: String::new(),
            query,
            fragment,
        };
        if let Some(after) = rest.strip_prefix("//") {
            let i = after.find('/').unwrap_or(after.len());
            remote.authority = after[..i].to_string();
            remote.raw_path = after[i..].to_string();
        } else if rest.starts_with('/') {
            remote.omit_host = true;
            remote.raw_path = rest.to_string();
        } else {
            remote.opaque = rest.to_string();
        }
        percent_decode(&remote.raw_path)?;
        Ok(remote)
    }

    /// The host and port (and any user info), e.g., an S3 bucket.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// The decoded path, e.g., `/key` for `s3://bucket/key` (Go's
    /// `URL.Path`).  Bytes that don't decode to UTF-8 are replaced.
    pub fn path(&self) -> String {
        let b = percent_decode(&self.raw_path).unwrap_or_default();
        String::from_utf8_lossy(&b).into_owned()
    }

    /// The path, escaped as Go's `URL.EscapedPath` escapes it: as written
    /// when that is a valid escaping, and otherwise re-escaped.
    pub fn escaped_path(&self) -> String {
        if valid_encoded_path(&self.raw_path) {
            return self.raw_path.clone();
        }
        let b = percent_decode(&self.raw_path).unwrap_or_default();
        escape_path(&b)
    }

    /// Go's `URL.JoinPath` with one element.  A joined path that doesn't
    /// unescape leaves the path as it was, as Go's (which ignores the
    /// error from its `setPath`) does.
    fn join(&self, name: &str) -> Remote {
        let p = url_join(&self.escaped_path(), name);
        let mut r = self.clone();
        if percent_decode(&p).is_ok() {
            r.raw_path = p;
        }
        r
    }
}

impl fmt::Display for Remote {
    /// Go's `URL.String`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.scheme)?;
        if !self.opaque.is_empty() {
            f.write_str(&self.opaque)?;
        } else {
            let path = self.escaped_path();
            if !(self.omit_host && self.authority.is_empty()) {
                if !self.authority.is_empty() || !path.is_empty() {
                    f.write_str("//")?;
                }
                f.write_str(&self.authority)?;
            }
            if !path.is_empty() && !path.starts_with('/') && !self.authority.is_empty() {
                f.write_str("/")?;
            }
            f.write_str(&path)?;
        }
        if let Some(q) = &self.query {
            write!(f, "?{q}")?;
        }
        if !self.fragment.is_empty() {
            write!(f, "#{}", self.fragment)?;
        }
        Ok(())
    }
}

/// Go's `URL.JoinPath` on an escaped path: `path.Join`, keeping a relative
/// path relative and a trailing slash on the last element.
fn url_join(escaped: &str, name: &str) -> String {
    let mut p = if escaped.starts_with('/') {
        clean(&format!("{escaped}/{name}"))
    } else {
        clean(&format!("/{escaped}/{name}"))[1..].to_string()
    };
    if name.ends_with('/') && !p.ends_with('/') {
        p.push('/');
    }
    p
}

/// Go's `shouldEscape(c, encodePath)`.
fn should_escape_path(c: u8) -> bool {
    !(c.is_ascii_alphanumeric()
        || matches!(
            c,
            b'-' | b'_'
                | b'.'
                | b'~'
                | b'$'
                | b'&'
                | b'+'
                | b','
                | b'/'
                | b':'
                | b';'
                | b'='
                | b'@'
        ))
}

/// Go's `escape(s, encodePath)`: `%XX` (upper-case hex) for each byte that
/// needs it.
fn escape_path(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    for &c in b {
        if should_escape_path(c) {
            out.push_str(&format!("%{c:02X}"));
        } else {
            out.push(c as char);
        }
    }
    out
}

/// Go's `validEncoded(s, encodePath)`: whether `s` has no byte that needs
/// escaping, counting the sub-delimiters, `[`, `]` and `%` as fine.
fn valid_encoded_path(s: &str) -> bool {
    s.bytes().all(|c| {
        matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'['
                | b']'
                | b'%'
        ) || !should_escape_path(c)
    })
}

/// The schemes Go knows (its `knownScheme`).
const SCHEMES: [&str; 5] = ["file", "stdio", "http", "https", "s3"];

/// The path an input is looked up by: "-" is standard input, as Go's
/// `Sources.Lookup` has it, and any other path is itself.
pub fn input_path(path: &str) -> &str {
    if path == "-" { "stdio:stdin" } else { path }
}

/// The scheme of `path` if Go's `ParseURI` takes it as a URI.
fn scheme(path: &str) -> Option<&'static str> {
    let i = path.find(':')?;
    SCHEMES.into_iter().find(|s| *s == &path[..i])
}

impl Uri {
    /// Resolves `path` as Go's `storage.ParseURI` does, failing with
    /// Go's `url.Parse` error (e.g., `parse "file:/x%zz": invalid URL
    /// escape "%zz"`).
    pub fn parse(path: &str) -> Result<Uri, String> {
        if path.is_empty() {
            return Ok(Uri::File(PathBuf::new()));
        }
        let Some(scheme) = scheme(path) else {
            return Ok(Uri::File(go_abs(path).into()));
        };
        let rest = &path[scheme.len() + 1..];
        let parse_err = |e| format!("parse {}: {e}", go_quote(path));
        let url_path = url_path(rest).map_err(parse_err)?;
        Ok(match scheme {
            "file" => Uri::File(bytes_path(url_path)),
            "stdio" => Uri::Stdio {
                path: String::from_utf8_lossy(&url_path).into_owned(),
                uri: path.to_string(),
            },
            _ => Uri::Remote(Remote::parse(scheme, rest).map_err(parse_err)?),
        })
    }

    /// The URI of `name` in the directory this URI names (Go's
    /// `URI.JoinPath`, which joins with `path.Join`, cleaning the result).
    pub fn join(&self, name: &str) -> Uri {
        match self {
            Uri::File(p) => {
                let p = p.to_string_lossy();
                Uri::File(clean(&join2(&p, name)).into())
            }
            Uri::Stdio { path, uri } => Uri::Stdio {
                path: clean(&join2(path, name)),
                uri: uri.clone(),
            },
            Uri::Remote(r) => Uri::Remote(r.join(name)),
        }
    }

    /// The scheme Go's storage router picks an engine by: "file" for a
    /// bare path or a `file:` URI, else the URI's scheme.
    pub fn scheme(&self) -> &'static str {
        match self {
            Uri::File(_) => "file",
            Uri::Stdio { .. } => "stdio",
            Uri::Remote(r) => r.scheme,
        }
    }

    /// For standard input: `Ok` if Go's stdio engine reads standard input
    /// for this path, else its error.
    pub fn stdio_input(path: &str, uri: &str) -> Result<(), String> {
        match path {
            "" | "stdin" => Ok(()),
            _ => Err(format!("cannot read from {}", go_quote(uri))),
        }
    }

    /// For output: whether Go's stdio engine writes standard error (true)
    /// or standard output (false) for this path, else its error.
    pub fn stdio_output(path: &str) -> Result<bool, String> {
        match path {
            "" | "stdout" => Ok(false),
            "stderr" => Ok(true),
            p => Err(format!("cannot write to '{p}'")),
        }
    }
}

impl fmt::Display for Uri {
    /// Go's `URI.String`: the file path of a local file, the URI as
    /// written for standard I/O, and the URL form of a remote URI.  (Go
    /// prints a `file:` URI with a host, which names no local path, in URL
    /// form; here such a URI is the local file its path names.)
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Uri::File(p) => write!(f, "{}", p.display()),
            Uri::Stdio { uri, .. } => f.write_str(uri),
            Uri::Remote(r) => write!(f, "{r}"),
        }
    }
}

/// Go's `URI.String` for `path`, as `anyio.ReadFormatFromPath` and
/// `isSeekable` compare it: the file path for a bare path or a local
/// `file:` URI (one with a path and no host), and otherwise the URI as
/// written.
pub fn go_string(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    match scheme(path) {
        None => go_abs(path),
        Some("file") => {
            let rest = &path[5..];
            let local = match rest.strip_prefix("//") {
                Some(after) => after.starts_with('/'),
                None => rest.starts_with('/'),
            };
            match url_path(rest) {
                Ok(p) if local && !p.is_empty() => String::from_utf8_lossy(&p).into_owned(),
                _ => path.to_string(),
            }
        }
        Some(_) => path.to_string(),
    }
}

/// Bytes as a path (on Unix, any bytes but NUL name a file).
fn bytes_path(b: Vec<u8>) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(OsString::from_vec(b))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(OsString::from(String::from_utf8_lossy(&b).into_owned()))
    }
}

/// Go's `%q` for the strings these errors quote, which are ASCII but for
/// rare exceptions (escaped as Rust's `{:?}` does, close to Go's).
fn go_quote(s: &str) -> String {
    format!("{s:?}")
}

/// Joins two paths with a slash (Go's `path.Join` before cleaning), where
/// an empty first path adds nothing.
fn join2(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The path of the part of a URL after its scheme, as `url.Parse` gives
/// it: after the authority of `//host/path`, the rest of `/path`, or
/// empty for an opaque part (which `url.Parse` doesn't decode); without
/// a query or fragment; and percent-decoded.
pub(crate) fn url_path(rest: &str) -> Result<Vec<u8>, String> {
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let p = if let Some(after) = rest.strip_prefix("//") {
        match after.find('/') {
            Some(i) => &after[i..],
            None => "",
        }
    } else if rest.starts_with('/') {
        rest
    } else {
        ""
    };
    percent_decode(p)
}

/// Decodes `%XX` escapes, failing as Go's `url.PathUnescape` does on a
/// malformed one.
fn percent_decode(s: &str) -> Result<Vec<u8>, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = |k: usize| b.get(k).and_then(|&c| (c as char).to_digit(16));
            match (hex(i + 1), hex(i + 2)) {
                (Some(h), Some(l)) => {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                _ => {
                    // Go quotes the escape and at most two bytes after it.
                    let end = (i + 3).min(b.len());
                    let esc = String::from_utf8_lossy(&b[i..end]);
                    return Err(format!("invalid URL escape {}", go_quote(&esc)));
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    Ok(out)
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
/// relative, then cleaned.
pub fn go_abs(path: &str) -> String {
    if path.starts_with('/') {
        return clean(path);
    }
    match go_getwd() {
        Some(dir) => clean(&format!("{dir}/{path}")),
        None => clean(path),
    }
}

/// Go's `path.Clean` (and `filepath.Clean` on Unix): removes `.` and
/// empty elements and each `..` with the element before it, lexically.
pub fn clean(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            p => parts.push(p),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(p: &str) -> Uri {
        Uri::File(p.into())
    }

    fn stdio(path: &str, uri: &str) -> Uri {
        Uri::Stdio {
            path: path.into(),
            uri: uri.into(),
        }
    }

    #[test]
    fn parses_as_go() {
        let p = |s| Uri::parse(s).unwrap();
        assert_eq!(p("/a/../b"), file("/b"));
        assert_eq!(p("S3://b/x"), file(&go_abs("S3:/b/x")));
        assert_eq!(p("-"), file(&go_abs("-")));
        assert_eq!(p(""), file(""));
        assert_eq!(p("s3:b").scheme(), "s3");
        assert_eq!(p("http:x").scheme(), "http");
        assert_eq!(p("https://h/x").scheme(), "https");
        assert_eq!(p("/a").scheme(), "file");
        assert_eq!(p("stdio:stdin").scheme(), "stdio");
        assert_eq!(p("stdio:stderr"), stdio("", "stdio:stderr"));
        assert_eq!(p("stdio:/x"), stdio("/x", "stdio:/x"));
        assert_eq!(p("file:rel.sup"), file(""));
        assert_eq!(p("file:rel%zz"), file(""));
        assert_eq!(p("file:///a/../b"), file("/a/../b"));
        assert_eq!(p("file://localhost/a%20b"), file("/a b"));
        assert_eq!(p("file:/a?q#f"), file("/a"));
        assert_eq!(
            Uri::parse("file:/x%zz"),
            Err(r#"parse "file:/x%zz": invalid URL escape "%zz""#.into())
        );
        assert_eq!(
            Uri::parse("file:/x%a"),
            Err(r#"parse "file:/x%a": invalid URL escape "%a""#.into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn decodes_to_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let Uri::File(p) = Uri::parse("file:/x%ff.sup").unwrap() else {
            panic!("not a file")
        };
        assert_eq!(p.as_os_str().as_bytes(), b"/x\xff.sup");
    }

    #[test]
    fn go_strings() {
        assert_eq!(go_string("/dev/../dev/stdin"), "/dev/stdin");
        assert_eq!(go_string("file:/dev/stdin"), "/dev/stdin");
        assert_eq!(go_string("file:///dev/fd/0"), "/dev/fd/0");
        assert_eq!(go_string("file://h/dev/stdin"), "file://h/dev/stdin");
        assert_eq!(go_string("stdio:stdin"), "stdio:stdin");
    }

    #[test]
    fn joins_as_go() {
        assert_eq!(file("").join("0.sup"), file("0.sup"));
        assert_eq!(file("/a/../d").join("0.sup"), file("/d/0.sup"));
        assert_eq!(
            stdio("", "stdio:x").join("0.sup"),
            stdio("0.sup", "stdio:x")
        );
    }

    /// Go's `ParseURI`, `String`, `JoinPath("x.bsup").String()`, `Path`
    /// and `Host` for remote URIs, from a Go program run on these inputs.
    #[test]
    fn remote_as_go() {
        for (uri, string, joined, path, host) in [
            (
                "s3://bucket/dir",
                "s3://bucket/dir",
                "s3://bucket/dir/x.bsup",
                "/dir",
                "bucket",
            ),
            (
                "s3://bucket",
                "s3://bucket",
                "s3://bucket/x.bsup",
                "",
                "bucket",
            ),
            ("s3:bucket", "s3:bucket", "s3:bucket", "", ""),
            ("s3:/a/b", "s3:/a/b", "s3:/a/b/x.bsup", "/a/b", ""),
            (
                "s3://b/a b/c",
                "s3://b/a%20b/c",
                "s3://b/a%20b/c/x.bsup",
                "/a b/c",
                "b",
            ),
            (
                "s3://b/a%20b",
                "s3://b/a%20b",
                "s3://b/a%20b/x.bsup",
                "/a b",
                "b",
            ),
            (
                "s3://b/a%2Fb",
                "s3://b/a%2Fb",
                "s3://b/a%2Fb/x.bsup",
                "/a/b",
                "b",
            ),
            ("s3://b/a!b", "s3://b/a!b", "s3://b/a!b/x.bsup", "/a!b", "b"),
            ("s3://b/(x)", "s3://b/(x)", "s3://b/(x)/x.bsup", "/(x)", "b"),
            (
                "https://h:80/p?q=1#f",
                "https://h:80/p?q=1#f",
                "https://h:80/p/x.bsup?q=1#f",
                "/p",
                "h:80",
            ),
            (
                "http://h/p/?x",
                "http://h/p/?x",
                "http://h/p/x.bsup?x",
                "/p/",
                "h",
            ),
            (
                "s3://b/dir/",
                "s3://b/dir/",
                "s3://b/dir/x.bsup",
                "/dir/",
                "b",
            ),
            ("s3://b/a?", "s3://b/a?", "s3://b/a/x.bsup?", "/a", "b"),
        ] {
            let u = Uri::parse(uri).unwrap();
            let Uri::Remote(r) = &u else {
                panic!("{uri}: not remote")
            };
            assert_eq!(u.to_string(), string, "{uri}");
            assert_eq!(u.join("x.bsup").to_string(), joined, "{uri}");
            assert_eq!(r.path(), path, "{uri}");
            assert_eq!(r.authority(), host, "{uri}");
            // Go's String parses back to an equal URI.
            assert_eq!(Uri::parse(string).unwrap().to_string(), string, "{uri}");
        }
        assert_eq!(
            Uri::parse("s3://b/x%zz"),
            Err(r#"parse "s3://b/x%zz": invalid URL escape "%zz""#.into())
        );
    }

    /// Go's TestURIStdio, TestURIFileString, TestURIParseEmpty and
    /// TestURISerializeEmpty: how URIs print.
    #[test]
    fn strings_as_go() {
        let s = |p| Uri::parse(p).unwrap().to_string();
        assert_eq!(s("stdio:stdout"), "stdio:stdout");
        assert_eq!(Uri::parse(&s("stdio:stdout")), Uri::parse("stdio:stdout"));
        assert_eq!(s("file:///databases/test"), "/databases/test");
        assert_eq!(s(""), "");
        assert_eq!(Uri::parse("").unwrap(), file(""));
    }

    /// Go's TestURIRelative: a relative path is resolved in the working
    /// directory.
    #[cfg(unix)]
    #[test]
    fn relative() {
        let dir = std::env::current_dir().unwrap();
        let want = dir.join("relative").join("path");
        assert_eq!(s_of("relative/path"), want.display().to_string());
    }

    fn s_of(p: &str) -> String {
        Uri::parse(p).unwrap().to_string()
    }

    /// Go's TestURIFileStringRoundTrip and
    /// TestParseURIWithBarePathContainingSpecialChars: characters that are
    /// special in URLs survive parsing and printing a bare path unescaped.
    #[cfg(unix)]
    #[test]
    fn bare_path_special_chars() {
        let p = "/tmp/a b/%?#";
        let u = Uri::parse(p).unwrap();
        assert_eq!(u, file(p));
        assert_eq!(u.to_string(), p);
        assert_eq!(Uri::parse(&u.to_string()).unwrap(), u);
    }

    /// Go's TestIssue2234: a colon in a bare path doesn't make it a URI.
    #[test]
    fn issue_2234() {
        let u = Uri::parse("http.06:28:42-07:00:00.log.gz").unwrap();
        assert_eq!(u.scheme(), "file");
        let Uri::File(p) = u else {
            panic!("not a file")
        };
        assert_eq!(
            p.file_name().unwrap().to_str(),
            Some("http.06:28:42-07:00:00.log.gz")
        );
    }

    #[test]
    fn cleans_as_go() {
        for (p, want) in [
            ("", "."),
            ("a/../..", ".."),
            ("/..", "/"),
            ("a//b/./c/", "a/b/c"),
            ("../a/../../b", "../../b"),
        ] {
            assert_eq!(clean(p), want, "{p}");
        }
    }
}

/// Go's Windows forms of `storage.ParseURI` for a bare path and of
/// `URI.Filepath` (`uri_windows.go`), with the parts of Go's Windows
/// `path/filepath` they use (`VolumeName`, `Clean`, `IsAbs`, `Abs`).
///
/// They are functions of strings, with the working directory passed in,
/// so that their tests run on every platform.  A URI's path is in slash form with a `/` in front of a drive
/// letter (`/c:/test/folder`), and a UNC path keeps its two leading
/// slashes (`//host/share`).
pub mod windows {
    /// Whether `c` separates path elements on Windows.
    fn is_slash(c: u8) -> bool {
        c == b'\\' || c == b'/'
    }

    /// Whether `path` starts with `prefix`, ignoring case and treating
    /// both slashes alike (Go's `pathHasPrefixFold`).
    fn has_prefix_fold(path: &[u8], prefix: &[u8]) -> bool {
        if path.len() < prefix.len() {
            return false;
        }
        let ok = path.iter().zip(prefix).all(|(&a, &b)| {
            if is_slash(b) {
                is_slash(a)
            } else {
                a.eq_ignore_ascii_case(&b)
            }
        });
        ok && (path.len() == prefix.len() || is_slash(path[prefix.len()]))
    }

    /// The length of a UNC volume `\\host\share` whose prefix (`\\`, or
    /// `\\.\UNC\`) is `prefix_len` bytes long (Go's `uncLen`).
    fn unc_len(path: &[u8], prefix_len: usize) -> usize {
        let mut count = 0;
        for (i, &c) in path.iter().enumerate().skip(prefix_len) {
            if is_slash(c) {
                count += 1;
                if count == 2 {
                    return i;
                }
            }
        }
        path.len()
    }

    /// The length of the volume name at the start of `path`: a drive
    /// (`c:`), a UNC volume (`\\host\share`) or a device path (`\\.\x`,
    /// `\\?\x`, `\??\x`) (Go's `volumeNameLen`).
    fn volume_name_len(path: &str) -> usize {
        let p = path.as_bytes();
        if p.len() >= 2 && p[1] == b':' {
            return 2;
        }
        if p.is_empty() || !is_slash(p[0]) {
            return 0;
        }
        if has_prefix_fold(p, br"\\.\UNC") {
            return unc_len(p, br"\\.\UNC\".len());
        }
        if has_prefix_fold(p, br"\\.") || has_prefix_fold(p, br"\\?") || has_prefix_fold(p, br"\??")
        {
            if p.len() == 3 {
                return 3;
            }
            // The volume is the prefix and the element after it.
            return match p[4..].iter().position(|&c| is_slash(c)) {
                Some(i) => 4 + i,
                None => p.len(),
            };
        }
        if p.len() >= 2 && is_slash(p[1]) {
            return unc_len(p, 2);
        }
        0
    }

    /// Go's `filepath.VolumeName` (before `FromSlash`): the volume at the
    /// start of `path`, e.g., `c:` or `\\host\share`.
    pub fn volume_name(path: &str) -> &str {
        &path[..volume_name_len(path)]
    }

    /// Go's `filepath.FromSlash`.
    pub fn from_slash(path: &str) -> String {
        path.replace('/', "\\")
    }

    /// Go's `filepath.ToSlash`.
    pub fn to_slash(path: &str) -> String {
        path.replace('\\', "/")
    }

    /// Go's `filepath.IsAbs`: a UNC or device path, or a drive with a root
    /// (`c:\x`; `c:x` and `\x` are relative).
    pub fn is_abs(path: &str) -> bool {
        let l = volume_name_len(path);
        if l == 0 {
            return false;
        }
        let p = path.as_bytes();
        if is_slash(p[0]) && is_slash(p[1]) {
            return true;
        }
        p.get(l).is_some_and(|&c| is_slash(c))
    }

    /// Go's `filepath.Clean` on Windows: removes `.` and empty elements
    /// and each `..` with the element before it, keeps the volume, and
    /// writes backslashes.
    pub fn clean(original: &str) -> String {
        let vol_len = volume_name_len(original);
        let path = &original[vol_len..];
        let o = original.as_bytes();
        if path.is_empty() {
            if vol_len > 1 && is_slash(o[0]) && is_slash(o[1]) {
                // A UNC volume alone.
                return from_slash(original);
            }
            return format!("{original}.");
        }
        let p = path.as_bytes();
        let rooted = is_slash(p[0]);
        let n = p.len();
        // `out` is the cleaned path after the volume.
        let mut out: Vec<u8> = Vec::with_capacity(n);
        let (mut r, mut dotdot) = (0, 0);
        if rooted {
            out.push(b'\\');
            (r, dotdot) = (1, 1);
        }
        while r < n {
            if is_slash(p[r]) || p[r] == b'.' && (r + 1 == n || is_slash(p[r + 1])) {
                // An empty or "." element.
                r += 1;
            } else if p[r] == b'.' && p[r + 1] == b'.' && (r + 2 == n || is_slash(p[r + 2])) {
                r += 2;
                if out.len() > dotdot {
                    // Back up to the previous separator, dropping it.
                    let mut w = out.len() - 1;
                    while w > dotdot && !is_slash(out[w]) {
                        w -= 1;
                    }
                    out.truncate(w);
                } else if !rooted {
                    if !out.is_empty() {
                        out.push(b'\\');
                    }
                    out.extend_from_slice(b"..");
                    dotdot = out.len();
                }
            } else {
                if rooted && out.len() != 1 || !rooted && !out.is_empty() {
                    out.push(b'\\');
                }
                while r < n && !is_slash(p[r]) {
                    out.push(p[r]);
                    r += 1;
                }
            }
        }
        if out.is_empty() {
            out.push(b'.');
        }
        // Go's postClean, which applies only when the result isn't a prefix
        // of the path as given (Go's lazybuf allocated a buffer).
        if vol_len == 0 && !p.starts_with(&out) {
            let first = out.iter().position(|&c| is_slash(c)).unwrap_or(out.len());
            if out[..first].contains(&b':') {
                // Keep `a/../c:` from becoming the drive `c:`.
                out.splice(0..0, *br".\");
            } else if out.len() >= 3 && is_slash(out[0]) && out[1] == b'?' && out[2] == b'?' {
                // Keep `\a\..\??\c:\x` from becoming a device path.
                out.splice(0..0, *br"\.");
            }
        }
        let out = String::from_utf8(out).expect("cleaning keeps UTF-8");
        from_slash(&format!("{}{out}", &original[..vol_len]))
    }

    /// Go's `filepath.Abs` on Windows, which resolves a relative path as
    /// the system's `GetFullPathName` does, against `cwd` (an absolute
    /// path): `\x` on the drive of `cwd`, and anything else in `cwd`.  (The
    /// system resolves `d:x` against the working directory of drive `d:`,
    /// which this takes to be its root.)
    pub fn abs(path: &str, cwd: &str) -> String {
        let path = if path.is_empty() { "." } else { path };
        if is_abs(path) {
            return clean(path);
        }
        let vol = volume_name(path);
        let full = if !vol.is_empty() {
            format!("{vol}\\{}", &path[vol.len()..])
        } else if is_slash(path.as_bytes()[0]) {
            format!("{}{path}", volume_name(cwd))
        } else {
            format!("{cwd}\\{path}")
        };
        clean(&full)
    }

    /// Go's `parseBarePath` on Windows: the URI path of a bare path,
    /// absolute, in slash form, with a `/` in front of a drive letter.
    pub fn parse_bare_path(path: &str, cwd: &str) -> String {
        url_path_of(&abs(path, cwd))
    }

    /// The URI path of an absolute file path: in slash form, with a `/` in
    /// front of a drive letter.
    pub fn url_path_of(path: &str) -> String {
        if volume_name_len(path) == 2 {
            to_slash(&format!("/{path}"))
        } else {
            to_slash(path)
        }
    }

    /// Go's `URI.Filepath` on Windows: the file path of a URI path, without
    /// the `/` in front of a drive letter and with backslashes.
    pub fn filepath(url_path: &str) -> String {
        let mut p = url_path;
        if p.starts_with('/') && volume_name_len(&p[1..]) == 2 {
            p = &p[1..];
        }
        from_slash(p)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const CWD: &str = r"c:\work\dir";

        /// Go's `ParseURI` of a bare path, then `String` (which is
        /// `Filepath` for a local file).
        fn parse(path: &str) -> String {
            filepath(&parse_bare_path(path, CWD))
        }

        // Go's TestURIWinVolume.
        #[test]
        fn volume() {
            let path = r"c:\test\folder";
            assert_eq!(parse_bare_path(path, CWD), "/c:/test/folder");
            assert_eq!(parse(path), path);
        }

        // Go's TestURIWinFileScheme: `file:///c:/test/folder` has the URL
        // path `/c:/test/folder`.
        #[test]
        fn file_scheme() {
            assert_eq!(filepath("/c:/test/folder"), r"c:\test\folder");
        }

        // Go's TestURIWinRelative.
        #[test]
        fn relative() {
            assert_eq!(parse(r"a\b\..\c"), r"c:\work\dir\a\c");
            assert_eq!(parse(r"\x\y"), r"c:\x\y");
            assert_eq!(parse(""), CWD);
        }

        // Go's TestURIWinUNCPath (superdb/zui#1284).
        #[test]
        fn unc_path() {
            for p in [r"\\34.82.284.241\foo", "//34.82.284.241/foo"] {
                assert_eq!(parse_bare_path(p, CWD), "//34.82.284.241/foo", "{p}");
                assert_eq!(parse(p), r"\\34.82.284.241\foo", "{p}");
            }
        }

        #[test]
        fn volume_names() {
            for (p, want) in [
                (r"c:\x", "c:"),
                ("c:", "c:"),
                (r"\\host\share\x", r"\\host\share"),
                ("//host/share", "//host/share"),
                (r"\\.\UNC\host\share\x", r"\\.\UNC\host\share"),
                (r"\\?\c:\x", r"\\?\c:"),
                (r"\x", ""),
                ("x", ""),
            ] {
                assert_eq!(volume_name(p), want, "{p}");
            }
        }

        // Cases from Go's filepath tests (wincleantests and cleantests).
        #[test]
        fn cleans_as_go() {
            for (p, want) in [
                (r"c:", r"c:."),
                (r"c:\", r"c:\"),
                (r"c:\abc", r"c:\abc"),
                (r"c:abc\..\..\.\.\", r"c:.."),
                (r"c:\abc\def\..\..", r"c:\"),
                (r"c:\..\abc", r"c:\abc"),
                (r"c:..\abc", r"c:..\abc"),
                (r"\", r"\"),
                (r"/", r"\"),
                (r"\\i\..\c$", r"\\i\..\c$"),
                (r"\\i\..\i\c$", r"\\i\..\i\c$"),
                (r"\\i\..\I\c$", r"\\i\..\I\c$"),
                (r"\\host\share\foo\..\bar", r"\\host\share\bar"),
                (r"//host/share/foo/../baz", r"\\host\share\baz"),
                (r"\\host\share\foo\..\..\..\..\bar", r"\\host\share\bar"),
                (r"\\.\C:\a\..\..\..\..\bar", r"\\.\C:\bar"),
                (r"\\.\C:\\\\a", r"\\.\C:\a"),
                (r"\\a\b\..\c", r"\\a\b\c"),
                (r"\\a\b", r"\\a\b"),
                (r".\c:", r".\c:"),
                (r".\c:\foo", r".\c:\foo"),
                (r".\c:foo", r".\c:foo"),
                (r"//abc", r"\\abc"),
                (r"///abc", r"\\\abc"),
                (r"//abc//", r"\\abc\\"),
                (r"\\?\C:\", r"\\?\C:\"),
                (r"\\?\C:\a", r"\\?\C:\a"),
                (r"a/../c:", r".\c:"),
                (r"a\..\c:", r".\c:"),
                (r"a/../c:/a", r".\c:\a"),
                (r"a/../../c:", r"..\c:"),
                (r"foo:bar", r"foo:bar"),
                (r"\a\..\??\c:\x", r"\.\??\c:\x"),
                ("", "."),
                ("abc/def/../..", "."),
                ("../../abc", r"..\..\abc"),
                ("abc//def//ghi", r"abc\def\ghi"),
                ("abc/def/../ghi", r"abc\ghi"),
                (r"c:\a\b\..\c", r"c:\a\c"),
                ("/abc/def/../../..", r"\"),
            ] {
                assert_eq!(clean(p), want, "{p}");
            }
        }
    }
}
