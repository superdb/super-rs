//! The local file system engine (Go's `storage.FileSystem`).

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use superdb_sio::goerr;

use super::replace::FileReplacer;
use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, ErrorKind, Result};

/// The mode Go's file engine creates files with (less the umask).
const FILE_MODE: u32 = 0o666;

/// The mode Go's file engine creates directories with (less the umask).
const DIR_MODE: u32 = 0o755;

/// The engine for local files: a URI's file path is the file.
///
/// Errors are Go's: a missing file is "file does not exist" (Go's
/// `fileErr` turns every not-exist error into the bare `fs.ErrNotExist`),
/// and any other failure is Go's `*fs.PathError` message, e.g., "open
/// /x: permission denied".
///
/// Go caches the directories it has made, to skip `MkdirAll` on later
/// puts; this engine doesn't, since a directory removed meanwhile (a
/// dropped table) would make a cached entry wrong, and checking costs
/// one `stat`.
#[derive(Debug, Default)]
pub struct FileSystem;

impl FileSystem {
    /// Returns the file engine (Go's `NewFileSystem`).
    pub fn new() -> FileSystem {
        FileSystem
    }
}

/// The local path of `uri`, which a router sends here only if it is a
/// file URI.
fn path_of(uri: &Uri) -> Result<&Path> {
    match uri {
        Uri::File(p) => Ok(p),
        _ => Err(Error::other(format!("not a file URI: {uri}"))),
    }
}

/// Go's `fileErr` over the path error of `op` on `path`.
fn file_error(op: &str, path: &Path, e: &io::Error) -> Error {
    if e.kind() == io::ErrorKind::NotFound {
        return Error::not_exist();
    }
    Error::other(goerr::path_error(op, path, e))
}

/// Makes the directory of `path` if it isn't there (Go's `checkPath`).
fn check_path(path: &Path) -> Result<()> {
    let dir = goerr::dir(path);
    if dir.as_os_str() == "." {
        return Ok(());
    }
    goerr::mkdir_all(&dir, DIR_MODE).map_err(|(e, msg)| {
        if e.kind() == io::ErrorKind::NotFound {
            Error::not_exist()
        } else {
            Error::other(msg)
        }
    })
}

impl Engine for FileSystem {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        let path = path_of(uri)?;
        let file = File::open(path).map_err(|e| file_error("open", path, &e))?;
        Ok(Box::new(FileReader {
            file,
            path: path.to_path_buf(),
        }))
    }

    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        let path = path_of(uri)?;
        check_path(path)?;
        // Go opens the target itself, which fails at once on a directory;
        // a rename over one would fail only at close.
        if path.is_dir() {
            return Err(file_error("open", path, &goerr::errno(libc::EISDIR)));
        }
        let r = FileReplacer::create(path, Some(FILE_MODE))?;
        Ok(Box::new(FileWriter(r)))
    }

    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        let path = path_of(uri)?;
        check_path(path)?;
        // O_EXCL: the open fails if the file exists, so one caller wins.
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(FILE_MODE);
        }
        let mut file = opts.open(path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                Error::new(ErrorKind::Exists, goerr::path_error("open", path, &e))
            } else {
                file_error("open", path, &e)
            }
        })?;
        if let Err(e) = file.write_all(data) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(Error::other(goerr::path_error("write", path, &e)));
        }
        Ok(())
    }

    fn delete(&self, uri: &Uri) -> Result<()> {
        let path = path_of(uri)?;
        remove(path).map_err(|e| file_error("remove", path, &e))
    }

    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        remove_all(path_of(uri)?)
    }

    fn exists(&self, uri: &Uri) -> Result<bool> {
        let path = path_of(uri)?;
        match std::fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(file_error("stat", path, &e)),
        }
    }

    fn size(&self, uri: &Uri) -> Result<u64> {
        let path = path_of(uri)?;
        let m = std::fs::metadata(path).map_err(|e| file_error("stat", path, &e))?;
        Ok(m.len())
    }

    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        let path = path_of(uri)?;
        let entries = std::fs::read_dir(path).map_err(|e| file_error("open", path, &e))?;
        let mut infos = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| file_error("readdirent", path, &e))?;
            // Like Go's DirEntry.Info, this doesn't follow symbolic links.
            let m = entry
                .metadata()
                .map_err(|e| Error::other(goerr::path_error("lstat", entry.path(), &e)))?;
            infos.push((entry.file_name(), m.len()));
        }
        // Go's os.ReadDir sorts by name, byte by byte.
        infos.sort_by(|a, b| a.0.as_encoded_bytes().cmp(b.0.as_encoded_bytes()));
        Ok(infos
            .into_iter()
            .map(|(name, size)| Info {
                name: name.to_string_lossy().into_owned(),
                size,
            })
            .collect())
    }
}

/// Go's `os.Remove`: unlinks a file or removes an empty directory, and
/// when both fail, returns the error that applies (rmdir's unless it says
/// the path isn't a directory).
fn remove(path: &Path) -> io::Result<()> {
    let e = match std::fs::remove_file(path) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e1) if e1.raw_os_error() != Some(libc::ENOTDIR) => Err(e1),
        Err(_) => Err(e),
    }
}

/// Go's `os.RemoveAll`: removes the file or directory tree at `path`,
/// succeeding if there is nothing there.
fn remove_all(path: &Path) -> Result<()> {
    let s = path.as_os_str().as_encoded_bytes();
    if s.is_empty() {
        // Go fails silently on the empty path.
        return Ok(());
    }
    // Go refuses a path whose last element is "." (e.g., "a/.").
    if s == b"." || s.ends_with(b"/.") {
        return Err(Error::other(goerr::path_error(
            "RemoveAll",
            path,
            &goerr::errno(libc::EINVAL),
        )));
    }
    let r = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    match r {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::other(goerr::path_error("unlinkat", path, &e))),
    }
}

/// A local file open for reading, whose errors are Go's for its path.
struct FileReader {
    file: File,
    path: PathBuf,
}

impl FileReader {
    fn read_error(&self, e: io::Error) -> io::Error {
        io::Error::new(e.kind(), goerr::path_error("read", &self.path, &e))
    }
}

impl Read for FileReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf).map_err(|e| self.read_error(e))
    }
}

impl Reader for FileReader {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        #[cfg(unix)]
        let r = std::os::unix::fs::FileExt::read_at(&self.file, buf, offset);
        #[cfg(windows)]
        let r = std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset);
        r.map_err(|e| self.read_error(e))
    }

    fn size(&self) -> Result<u64> {
        let m = self
            .file
            .metadata()
            .map_err(|e| file_error("stat", &self.path, &e))?;
        Ok(m.len())
    }
}

/// The file engine's writer: a [`FileReplacer`] whose file gets Go's file
/// engine's mode.
struct FileWriter(FileReplacer);

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Writer for FileWriter {
    fn close(self: Box<Self>) -> Result<()> {
        self.0.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{get, put};

    fn uri(p: &Path) -> Uri {
        Uri::parse(p.to_str().unwrap()).unwrap()
    }

    #[test]
    fn put_get_creates_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let u = uri(&tmp.path().join("a/b/c.bsup"));
        put(&fs, &u, b"hello").unwrap();
        assert_eq!(get(&fs, &u).unwrap(), b"hello");
        assert_eq!(fs.size(&u).unwrap(), 5);
        assert!(fs.exists(&u).unwrap());
        let r = fs.get(&u).unwrap();
        assert_eq!(r.size().unwrap(), 5);
        let mut buf = [0; 3];
        assert_eq!(r.read_at(&mut buf, 2).unwrap(), 3);
        assert_eq!(&buf, b"llo");
        // A put replaces.
        put(&fs, &u, b"bye").unwrap();
        assert_eq!(get(&fs, &u).unwrap(), b"bye");
    }

    /// Files and directories get Go's modes, 0666 and 0755, less the
    /// umask.
    #[cfg(unix)]
    #[test]
    fn modes_as_go() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let reference = tmp.path().join("reference");
        File::create(&reference).unwrap();
        let p = tmp.path().join("d/x");
        put(&fs, &uri(&p), b"x").unwrap();
        assert_eq!(mode(&p), mode(&reference));
        let q = tmp.path().join("e/y");
        fs.put_if_not_exists(&uri(&q), b"y").unwrap();
        assert_eq!(mode(&q), mode(&reference));
        // The umask's read and write bits, from the file's mode.
        let umask = 0o666 & !mode(&reference);
        assert_eq!(mode(&tmp.path().join("d")), 0o755 & !umask);
    }

    /// A writer dropped without close leaves the old object and no
    /// temporary file.
    #[test]
    fn dropped_writer_aborts() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let u = uri(&tmp.path().join("HEAD"));
        put(&fs, &u, b"1").unwrap();
        let mut w = fs.put(&u).unwrap();
        w.write_all(b"2").unwrap();
        drop(w);
        assert_eq!(get(&fs, &u).unwrap(), b"1");
        let mut w = fs.put(&u).unwrap();
        w.write_all(b"3").unwrap();
        w.abort();
        assert_eq!(get(&fs, &u).unwrap(), b"1");
        let names: Vec<_> = fs
            .list(&uri(tmp.path()))
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names, ["HEAD"]);
        // Nothing appears for a new object either.
        let v = uri(&tmp.path().join("new"));
        drop(fs.put(&v).unwrap());
        assert!(!fs.exists(&v).unwrap());
    }

    #[test]
    fn put_if_not_exists_once() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let p = tmp.path().join("j/1.bsup");
        let u = uri(&p);
        fs.put_if_not_exists(&u, b"first").unwrap();
        let e = fs.put_if_not_exists(&u, b"second").unwrap_err();
        assert!(e.is_exists());
        assert_eq!(e.to_string(), format!("open {}: file exists", p.display()));
        assert_eq!(get(&fs, &u).unwrap(), b"first");
    }

    /// Of many writers racing for one entry, exactly one wins, and the
    /// entry holds its data.
    #[test]
    fn put_if_not_exists_races() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = std::sync::Arc::new(FileSystem::new());
        for n in 0..20 {
            let u = uri(&tmp.path().join(format!("journal/{n}.bsup")));
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let (fs, u) = (fs.clone(), u.clone());
                    std::thread::spawn(move || {
                        fs.put_if_not_exists(&u, format!("writer {i}").as_bytes())
                            .map(|_| i)
                    })
                })
                .collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
            assert_eq!(winners.len(), 1, "{results:?}");
            for r in &results {
                if let Err(e) = r {
                    assert!(e.is_exists(), "{e}");
                }
            }
            assert_eq!(
                get(&*fs, &u).unwrap(),
                format!("writer {}", winners[0]).as_bytes()
            );
        }
    }

    #[test]
    fn errors_as_go() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let missing = uri(&tmp.path().join("missing"));
        for e in [
            fs.get(&missing).err().unwrap(),
            fs.delete(&missing).unwrap_err(),
            fs.size(&missing).unwrap_err(),
            fs.list(&missing).unwrap_err(),
        ] {
            assert!(e.is_not_exist());
            assert_eq!(e.to_string(), "file does not exist");
        }
        assert!(!fs.exists(&missing).unwrap());
        // A directory opens, but reading it fails.
        let d = tmp.path().join("dir");
        std::fs::create_dir(&d).unwrap();
        let err = get(&fs, &uri(&d)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("read {}: is a directory", d.display())
        );
        let err = fs.put(&uri(&d)).err().unwrap();
        assert_eq!(
            err.to_string(),
            format!("open {}: is a directory", d.display())
        );
        // A file in the way of a directory.
        let f = tmp.path().join("file");
        std::fs::write(&f, "x").unwrap();
        let err = fs
            .put_if_not_exists(&uri(&f.join("lake/x")), b"")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("mkdir {}: not a directory", f.display())
        );
    }

    #[test]
    fn deletes_as_go() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        let d = tmp.path().join("t");
        put(&fs, &uri(&d.join("data/1.bsup")), b"1").unwrap();
        put(&fs, &uri(&d.join("data/2.bsup")), b"2").unwrap();
        // Go's os.Remove fails on a directory that isn't empty...
        let err = fs.delete(&uri(&d.join("data"))).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("remove {}: directory not empty", d.join("data").display())
        );
        fs.delete(&uri(&d.join("data/1.bsup"))).unwrap();
        fs.delete(&uri(&d.join("data/2.bsup"))).unwrap();
        // ...and removes an empty one.
        fs.delete(&uri(&d.join("data"))).unwrap();
        put(&fs, &uri(&d.join("x/y/z")), b"z").unwrap();
        fs.delete_by_prefix(&uri(&d)).unwrap();
        assert!(!d.exists());
        // A missing prefix is fine, and a file is removed.
        fs.delete_by_prefix(&uri(&d)).unwrap();
        let f = tmp.path().join("f");
        put(&fs, &uri(&f), b"").unwrap();
        fs.delete_by_prefix(&uri(&f)).unwrap();
        assert!(!f.exists());
    }

    /// Entries come sorted by name, byte by byte, as Go's `os.ReadDir`
    /// sorts them, with their sizes; directories are included.
    #[test]
    fn lists_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileSystem::new();
        for name in ["b", "a", "Z", "10.bsup", "9.bsup", "_x", "é", "HEAD"] {
            put(&fs, &uri(&tmp.path().join(name)), name.as_bytes()).unwrap();
        }
        std::fs::create_dir(tmp.path().join("commits")).unwrap();
        let infos = fs.list(&uri(tmp.path())).unwrap();
        let names: Vec<_> = infos.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "10.bsup", "9.bsup", "HEAD", "Z", "_x", "a", "b", "commits", "é"
            ]
        );
        assert_eq!(infos[0].size, 7);
    }
}
