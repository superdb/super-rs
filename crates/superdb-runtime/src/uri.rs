//! What a path names, as Go's `storage.ParseURI` and storage engines see
//! it.
//!
//! Go treats a path as a URI only when the text before its first `:` is
//! exactly (case-sensitively) one of the schemes it knows: `file`,
//! `stdio`, `http`, `https` or `s3`.  Anything else is a bare path, which
//! names a local file by its absolute path, cleaned lexically
//! (`filepath.Abs`), so `nosuch/../a.sup` opens `./a.sup` even though
//! `nosuch` doesn't exist.
//!
//! A URI is parsed as Go's `url.Parse` parses it.  So `file:///a/b`,
//! `file://host/a/b` and `file:/a/b` have the path `/a/b` (not cleaned,
//! and percent-decoded), while `file:rel` and `stdio:stderr` are opaque
//! URIs whose path is empty: Go's file engine then opens "" ("file does
//! not exist"), and its stdio engine reads standard input or writes
//! standard output.

/// A path, resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Uri {
    /// A local file, by the path to open: absolute and clean for a bare
    /// path, as given (and possibly relative or empty) for a `file:` URI.
    File(String),
    /// Standard input or output, by Go's URL path, which is empty for an
    /// opaque URI like `stdio:stdin` (see [`Uri::stdio_input`] and
    /// [`Uri::stdio_output`]).
    Stdio(String),
    /// A remote object, by its scheme ("http", "https" or "s3"), which
    /// the Rust port doesn't read or write yet.
    Remote(&'static str),
}

/// The schemes Go knows (its `knownScheme`).
const SCHEMES: [&str; 5] = ["file", "stdio", "http", "https", "s3"];

impl Uri {
    /// Resolves `path` as Go's `storage.ParseURI` does.  "-" is standard
    /// input (or output), as Go's callers map it to "stdio:stdin".
    pub fn parse(path: &str) -> Uri {
        if path == "-" {
            return Uri::Stdio(String::new());
        }
        let scheme = match path.find(':') {
            Some(i) => SCHEMES.into_iter().find(|s| *s == &path[..i]),
            None => None,
        };
        let Some(scheme) = scheme else {
            return Uri::File(go_abs(path));
        };
        let url_path = url_path(&path[scheme.len() + 1..]);
        match scheme {
            "file" => Uri::File(url_path),
            "stdio" => Uri::Stdio(url_path),
            "http" => Uri::Remote("http"),
            "https" => Uri::Remote("https"),
            _ => Uri::Remote("s3"),
        }
    }

    /// The URI of `name` in the directory this URI names (Go's
    /// `URI.JoinPath`, which joins with `path.Join`, cleaning the result).
    pub fn join(&self, name: &str) -> Uri {
        match self {
            Uri::File(p) => Uri::File(clean(&join2(p, name))),
            Uri::Stdio(p) => Uri::Stdio(clean(&join2(p, name))),
            Uri::Remote(s) => Uri::Remote(s),
        }
    }

    /// For standard input: `Ok` if Go's stdio engine reads standard input
    /// for this path, else its error.
    pub fn stdio_input(path: &str) -> Result<(), String> {
        match path {
            "" | "stdin" => Ok(()),
            p => Err(format!("cannot read from \"stdio:{p}\"")),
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
/// empty for an opaque part; without a query or fragment; and
/// percent-decoded.
fn url_path(rest: &str) -> String {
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

/// Decodes `%XX` escapes, leaving a malformed escape as it is.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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

    #[test]
    fn parses_as_go() {
        assert_eq!(Uri::parse("/a/../b"), Uri::File("/b".into()));
        assert_eq!(Uri::parse("S3://b/x"), Uri::File(go_abs("S3:/b/x")));
        assert_eq!(Uri::parse("s3:b"), Uri::Remote("s3"));
        assert_eq!(Uri::parse("http:x"), Uri::Remote("http"));
        assert_eq!(Uri::parse("stdio:stderr"), Uri::Stdio("".into()));
        assert_eq!(Uri::parse("stdio:/x"), Uri::Stdio("/x".into()));
        assert_eq!(Uri::parse("file:rel.sup"), Uri::File("".into()));
        assert_eq!(Uri::parse("file:///a/../b"), Uri::File("/a/../b".into()));
        assert_eq!(
            Uri::parse("file://localhost/a%20b"),
            Uri::File("/a b".into())
        );
        assert_eq!(Uri::parse("file:/a?q#f"), Uri::File("/a".into()));
        assert_eq!(Uri::parse("-"), Uri::Stdio("".into()));
    }

    #[test]
    fn joins_as_go() {
        assert_eq!(
            Uri::File("".into()).join("0.sup"),
            Uri::File("0.sup".into())
        );
        assert_eq!(
            Uri::File("/a/../d".into()).join("0.sup"),
            Uri::File("/d/0.sup".into())
        );
        assert_eq!(
            Uri::Stdio("".into()).join("0.sup"),
            Uri::Stdio("0.sup".into())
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
