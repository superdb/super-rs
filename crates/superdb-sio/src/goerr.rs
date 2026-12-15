//! Go's wording of operating-system errors, for code that must fail with
//! the messages Go's does (e.g., "open /x: permission denied").
//!
//! Go formats a failed system call as a `*fs.PathError`, "op path: text",
//! where the text is the C library's message with a lowercase first
//! letter.  Rust's `io::Error` prints the C library's message as is, with
//! " (os error N)" appended, so it needs rewording.
//!
//! (The `super` binary, `superdb-runtime` and `superdb-compiler` each have
//! a private copy of some of this from before this module existed.)

use std::io;
use std::path::{Path, PathBuf};

/// Go's text for an errno (its `syscall.Errno.Error`): the C library's
/// message with a lowercase first letter (e.g., "no such file or
/// directory").
pub fn errno_text(e: &io::Error) -> String {
    if e.raw_os_error().is_none() {
        // Rust refuses a path with a NUL byte itself, where the system
        // call Go makes fails with EINVAL.
        if e.kind() == io::ErrorKind::InvalidInput {
            return "invalid argument".into();
        }
        return e.to_string();
    }
    let s = e.to_string();
    let s = match s.rfind(" (os error ") {
        Some(i) => &s[..i],
        None => &s,
    };
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Go's `*fs.PathError` message, "op path: errno text".
pub fn path_error(op: &str, path: impl AsRef<Path>, e: &io::Error) -> String {
    format!("{op} {}: {}", path.as_ref().display(), errno_text(e))
}

/// The error of the C library's `errno`, e.g., `libc::ENOTDIR`.
pub fn errno(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// Go's `filepath.Dir` on Unix: the path without its last element, "."
/// for a bare name and "/" for the root.
pub fn dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(d) if d.as_os_str().is_empty() => ".".into(),
        Some(d) => d.to_path_buf(),
        None if path.has_root() => "/".into(),
        None => ".".into(),
    }
}

/// Go's `os.MkdirAll(path, perm)`: makes `path` and any missing parents,
/// with `perm` (less the umask), failing with Go's error for the first
/// directory it can't make (e.g., "mkdir /etc/passwd: not a directory").
/// The error is the I/O error, for its kind, and Go's message.
pub fn mkdir_all(path: &Path, perm: u32) -> Result<(), (io::Error, String)> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => {
            let e = errno(libc::ENOTDIR);
            let msg = path_error("mkdir", path, &e);
            return Err((e, msg));
        }
        Err(_) => {}
    }
    // Go makes the parent first (ignoring trailing separators, as
    // `Path::parent` does), stopping at the root.
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && parent.parent().is_some()
    {
        mkdir_all(parent, perm)?;
    }
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(perm);
    }
    #[cfg(not(unix))]
    let _ = perm;
    match builder.create(path) {
        Ok(()) => Ok(()),
        // Another process may have made it meanwhile, as Go allows.
        Err(e) => match std::fs::metadata(path) {
            Ok(m) if m.is_dir() => Ok(()),
            _ => {
                let msg = path_error("mkdir", path, &e);
                Err((e, msg))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_as_go() {
        let e = errno(libc::ENOENT);
        assert_eq!(errno_text(&e), "no such file or directory");
        assert_eq!(
            path_error("open", "/x", &errno(libc::EACCES)),
            "open /x: permission denied"
        );
        assert_eq!(dir(Path::new("a")), Path::new("."));
        assert_eq!(dir(Path::new("/a")), Path::new("/"));
        assert_eq!(dir(Path::new("/a/b")), Path::new("/a"));
    }

    #[test]
    fn mkdir_all_as_go() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("a/b/c");
        mkdir_all(&d, 0o755).unwrap();
        assert!(d.is_dir());
        mkdir_all(&d, 0o755).unwrap();
        let f = tmp.path().join("f");
        std::fs::write(&f, "").unwrap();
        let (e, msg) = mkdir_all(&f.join("x/y"), 0o755).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTDIR));
        assert_eq!(msg, format!("mkdir {}: not a directory", f.display()));
    }
}
