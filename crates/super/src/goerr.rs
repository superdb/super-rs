//! Go's wording of operating-system errors, so `super` fails with the
//! messages Go's does (e.g., "open x: permission denied", or "file does
//! not exist" from Go's storage engine).

use std::io;

/// Go's text for an errno (its `syscall.Errno.Error`), which is the C
/// library's message with a lowercase first letter (e.g., "no such file
/// or directory").
pub fn errno_text(e: &io::Error) -> String {
    if e.raw_os_error().is_none() {
        return e.to_string();
    }
    // Rust's message is the C library's with " (os error N)" appended.
    let s = e.to_string();
    let s = match s.rfind(" (os error ") {
        Some(i) => &s[..i],
        None => &s,
    };
    lower_first(s)
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Go's `*fs.PathError` message, "op path: errno text", for the path
/// made absolute, since Go's storage engine opens files and makes
/// directories by absolute path.
pub fn path_error(op: &str, path: &str, e: &io::Error) -> String {
    let path = superdb_runtime::exec::go_abs(path);
    format!("{op} {path}: {}", errno_text(e))
}

/// Go's storage `fileErr` over a `*fs.PathError`: a missing file is
/// "file does not exist" (Go's `fs.ErrNotExist`), anything else the path
/// error.
pub fn file_error(op: &str, path: &str, e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::NotFound {
        return "file does not exist".into();
    }
    path_error(op, path, e)
}

/// Go's `os.MkdirAll` with its errors.
pub fn mkdir_all(path: &str) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(path_error(
                "mkdir",
                path,
                &io::Error::from_raw_os_error(libc::ENOTDIR),
            ));
        }
        Err(_) => {}
    }
    // Go strips trailing separators, then makes the parent first.
    let trimmed = path.trim_end_matches('/');
    if let Some(i) = trimmed.rfind('/')
        && i > 0
    {
        mkdir_all(&trimmed[..i])?;
    }
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) => match std::fs::metadata(path) {
            Ok(m) if m.is_dir() => Ok(()),
            _ => Err(path_error("mkdir", path, &e)),
        },
    }
}

/// Go's `filepath.Dir`.
pub fn dir(path: &str) -> String {
    let p = std::path::Path::new(path);
    match p.parent() {
        Some(d) if d.as_os_str().is_empty() => ".".into(),
        Some(d) => d.display().to_string(),
        None => {
            if path.starts_with('/') {
                "/".into()
            } else {
                ".".into()
            }
        }
    }
}
