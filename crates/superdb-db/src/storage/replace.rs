//! Atomic file replacement (Go's `pkg/fs` `Replacer` and `ReplaceFile`).
//!
//! A [`FileReplacer`] writes a temporary file next to the target and, on
//! [`FileReplacer::close`], renames it over the target, so readers see
//! either the old content or the new, never a mix.  Go uses it for config
//! files (the service's portfile, the client's credentials); the file
//! engine's writer works the same way.

#[cfg(unix)]
use std::fs::Permissions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use superdb_sio::goerr;
use tempfile::NamedTempFile;

use crate::error::{Error, Result};

/// A file being replaced atomically (Go's `fs.Replacer`).  Either
/// [`close`](FileReplacer::close) it, which renames the temporary file
/// over the target, or drop it (or [`abort`](FileReplacer::abort) it),
/// which removes the temporary file and leaves the target as it was.
pub struct FileReplacer {
    tmp: NamedTempFile,
    path: PathBuf,
    perm: Option<u32>,
    /// The error of a failed write, which close returns again, as Go's
    /// does.
    failed: Option<String>,
}

impl FileReplacer {
    /// Starts replacing the file at `path` (made absolute, as Go's is)
    /// with a temporary file named `.tmp-<name>` and a random suffix in the
    /// same directory.  On close, the file gets the permissions `perm`
    /// exactly, regardless of the umask, as Go's `os.Chmod` gives it.
    pub fn new(path: impl AsRef<Path>, perm: u32) -> Result<FileReplacer> {
        let mut r = FileReplacer::create(path.as_ref(), None)?;
        r.perm = Some(perm);
        Ok(r)
    }

    /// Starts a replacement whose file is created with the permissions
    /// `mode` less the umask (as `open(2)` applies it), without a chmod on
    /// close.  The file engine's writer uses this with 0666, the mode Go's
    /// file engine opens its files with.
    pub(crate) fn create(path: &Path, mode: Option<u32>) -> Result<FileReplacer> {
        let path = std::path::absolute(path).map_err(|e| Error::other(e.to_string()))?;
        let dir = goerr::dir(&path);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let prefix = format!(".tmp-{name}");
        let mut b = tempfile::Builder::new();
        b.prefix(&prefix);
        #[cfg(unix)]
        if let Some(mode) = mode {
            b.permissions(permissions(mode));
        }
        #[cfg(not(unix))]
        let _ = mode;
        let tmp = b
            .tempfile_in(&dir)
            .map_err(|e| Error::other(goerr::path_error("open", dir.join(&prefix), &e)))?;
        Ok(FileReplacer {
            tmp,
            path,
            perm: None,
            failed: None,
        })
    }

    /// The path of the file being replaced.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Finishes the replacement: renames the temporary file over the
    /// target.  If a write failed, the target is left as it was and the
    /// write's error is returned again, as Go's does.
    pub fn close(self) -> Result<()> {
        if let Some(msg) = self.failed {
            // Dropping the temporary file removes it.
            return Err(Error::other(msg));
        }
        #[cfg(unix)]
        if let Some(perm) = self.perm {
            std::fs::set_permissions(self.tmp.path(), permissions(perm))
                .map_err(|e| Error::other(goerr::path_error("chmod", self.tmp.path(), &e)))?;
        }
        let path = self.path;
        self.tmp.persist(&path).map_err(|e| {
            Error::other(format!(
                "rename {} {}: {}",
                e.file.path().display(),
                path.display(),
                goerr::errno_text(&e.error)
            ))
        })?;
        Ok(())
    }

    /// Abandons the replacement, leaving the target as it was (Go's
    /// `Abort`).  Dropping the replacer does the same.
    pub fn abort(self) {}
}

impl Write for FileReplacer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tmp.write(buf).map_err(|e| {
            let msg = goerr::path_error("write", &self.path, &e);
            self.failed = Some(msg.clone());
            io::Error::new(e.kind(), msg)
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tmp.flush()
    }
}

/// Unix permissions `mode`.  (Elsewhere, files get the system's
/// default permissions.)
#[cfg(unix)]
fn permissions(mode: u32) -> Permissions {
    use std::os::unix::fs::PermissionsExt;
    Permissions::from_mode(mode)
}

/// Replaces the file at `path` with what `f` writes, atomically, with the
/// permissions `perm` (Go's `fs.ReplaceFile`).  If `f` fails, the file is
/// left as it was and `f`'s error is returned.
pub fn replace_file<F>(path: impl AsRef<Path>, perm: u32, f: F) -> Result<()>
where
    F: FnOnce(&mut dyn Write) -> Result<()>,
{
    let mut r = FileReplacer::new(path, perm)?;
    f(&mut r)?;
    r.close()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Go's TestReplaceFileAbort.
    #[test]
    fn abort_keeps_old_content() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("file1");
        std::fs::write(&p, "data1").unwrap();
        let err = replace_file(&p, 0o666, |w| {
            w.write_all(b"data2").unwrap();
            Err(Error::other("fake error"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "fake error");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "data1");
        // The temporary file is gone.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replaces_with_perm() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("creds.json");
        std::fs::write(&p, "old").unwrap();
        replace_file(&p, 0o600, |w| {
            w.write_all(b"new").map_err(|e| Error::other(e.to_string()))
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A dropped replacer leaves the file and no temporary file.
        let mut r = FileReplacer::new(&p, 0o600).unwrap();
        r.write_all(b"newer").unwrap();
        drop(r);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
