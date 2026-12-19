//! `cargo xtask import-tests`: copies the ztests, their data and the book
//! from a Go super tree into this repository.
//!
//! What it copies, from the files git tracks in the Go tree:
//!
//! - to `ztests/`, at the same path relative to the Go tree's root, every
//!   file that isn't Go code (`*.go`) and has a path component named
//!   `ztests` or `testdata`, plus the few other data files the port's tests
//!   read ([`EXTRA`]).  So `runtime/ztests/op/sort.yaml` in Go is
//!   `ztests/runtime/ztests/op/sort.yaml` here, test ids (paths relative to
//!   `ztests/`) are Go's, and the relative paths in the tests (`source:
//!   ../../testdata/babble.sup`) still work;
//! - to `book/`, the whole of Go's `book/`.
//!
//! It deletes the files under `ztests/` and `book/` that the Go tree no
//! longer has (except [`KEEP`], which are this repository's own, and the
//! build outputs under [`IGNORE`]), writes the Go commit to
//! `port/SUPER_PIN`, and reports the files it added, removed and changed.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;

/// Files outside `ztests` and `testdata` directories that the port's tests
/// read: the parser's query lists (superdb-compiler's parser tests and
/// corpora) and a SUP file (xtask's sup test reads every `.sup` file).
pub const EXTRA: &[&str] = &[
    "compiler/parser/invalid.spq",
    "compiler/parser/valid.spq",
    "sup/test.sup",
];

/// Files under the destination directories that belong to this
/// repository, not the Go tree, so the import leaves them alone.
pub const KEEP: &[&str] = &["ztests/README.md"];

/// Directories under the destination that hold build outputs (see the
/// book's .gitignore), which the import neither compares nor deletes.
pub const IGNORE: &[&str] = &["book/book/", "book/node_modules/"];

#[derive(Args)]
pub struct ImportArgs {
    /// The Go super tree (a git checkout) to import from.
    #[arg(long, value_name = "DIR")]
    from: PathBuf,
    /// Report what would change without changing anything.
    #[arg(long)]
    dry_run: bool,
    /// The repository to import into.  [default: this workspace]
    #[arg(long, value_name = "DIR")]
    to: Option<PathBuf>,
}

/// A file to import: its path in the Go tree, which is also its path
/// under the destination directory, and whether it's executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub rel: String,
    pub exec: bool,
}

/// Where a Go file goes in this repository, or `None` if it isn't
/// imported.
pub fn destination(rel: &str) -> Option<String> {
    if rel.starts_with("book/") {
        return Some(rel.to_string());
    }
    if rel.ends_with(".go") {
        return None;
    }
    let dirs = rel.rsplit_once('/').map_or("", |(d, _)| d);
    if dirs.split('/').any(|c| c == "ztests" || c == "testdata") || EXTRA.contains(&rel) {
        return Some(format!("ztests/{rel}"));
    }
    None
}

/// The files git tracks in `tree`, with their exec bits.
fn tracked(tree: &Path) -> Result<Vec<Source>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(tree)
        .args(["ls-files", "--stage", "-z"])
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{} is not a git checkout: {}",
            tree.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut files = Vec::new();
    for entry in out.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        // <mode> <object> <stage>\t<path>
        let entry = String::from_utf8_lossy(entry);
        let (meta, rel) = entry
            .split_once('\t')
            .ok_or_else(|| format!("unexpected git ls-files output: {entry:?}"))?;
        let mode = meta.split(' ').next().unwrap_or("");
        match mode {
            "100644" | "100755" => files.push(Source {
                rel: rel.to_string(),
                exec: mode == "100755",
            }),
            // Symlinks and submodules: none in the parts imported, and
            // they'd need more than a copy.
            _ if destination(rel).is_some() => {
                return Err(format!("{rel}: can't import a file of git mode {mode}"));
            }
            _ => {}
        }
    }
    Ok(files)
}

/// The commit `tree` is at, with "-dirty" if its tracked files differ
/// from it.
fn commit(tree: &Path) -> Result<String, String> {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(tree)
            .args(args)
            .output()
            .map_err(|e| format!("running git: {e}"))
    };
    let out = git(&["rev-parse", "HEAD"])?;
    if !out.status.success() {
        return Err(format!("can't get the commit of {}", tree.display()));
    }
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let status = git(&["status", "--porcelain", "--untracked-files=no"])?;
    if !status.stdout.is_empty() {
        return Ok(format!("{head}-dirty"));
    }
    Ok(head)
}

/// The files now under `dir` (relative to `root`), with their exec bits.
fn existing(root: &Path, dir: &str) -> io::Result<BTreeMap<String, bool>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, bool>) -> io::Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .expect("under root")
                .to_string_lossy()
                .into_owned();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                if !IGNORE.contains(&format!("{rel}/").as_str()) {
                    walk(root, &path, out)?;
                }
            } else if !KEEP.contains(&rel.as_str()) {
                let exec = entry.metadata()?.permissions().mode() & 0o111 != 0;
                out.insert(rel, exec);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(root, &root.join(dir), &mut out)?;
    Ok(out)
}

/// What an import changes.
#[derive(Default, Debug)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub unchanged: usize,
}

pub fn import_tests(args: ImportArgs) -> Result<(), String> {
    let to = match args.to {
        Some(p) => p,
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
    };
    let to = to
        .canonicalize()
        .map_err(|e| format!("{}: {e}", to.display()))?;
    let from = args
        .from
        .canonicalize()
        .map_err(|e| format!("{}: {e}", args.from.display()))?;
    if !from.join("book/book.toml").is_file() {
        return Err(format!("{} is not a super tree", from.display()));
    }
    let commit = commit(&from)?;

    let mut want: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for src in tracked(&from)? {
        if let Some(dest) = destination(&src.rel) {
            want.insert(dest, (src.rel, src.exec));
        }
    }
    let mut have = existing(&to, "ztests").map_err(|e| format!("ztests: {e}"))?;
    have.extend(existing(&to, "book").map_err(|e| format!("book: {e}"))?);

    let mut changes = Changes::default();
    for (dest, (rel, exec)) in &want {
        let data = fs::read(from.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
        let same = match have.get(dest) {
            None => {
                changes.added.push(dest.clone());
                false
            }
            Some(&had_exec) => {
                let old = fs::read(to.join(dest)).map_err(|e| format!("{dest}: {e}"))?;
                if old == data && had_exec == *exec {
                    changes.unchanged += 1;
                    true
                } else {
                    changes.changed.push(dest.clone());
                    false
                }
            }
        };
        if !same && !args.dry_run {
            let path = to.join(dest);
            fs::create_dir_all(path.parent().expect("has a parent"))
                .map_err(|e| format!("{dest}: {e}"))?;
            fs::write(&path, &data).map_err(|e| format!("{dest}: {e}"))?;
            let mode = if *exec { 0o755 } else { 0o644 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))
                .map_err(|e| format!("{dest}: {e}"))?;
        }
    }
    for dest in have.keys().filter(|d| !want.contains_key(*d)) {
        changes.removed.push(dest.clone());
        if !args.dry_run {
            let path = to.join(dest);
            fs::remove_file(&path).map_err(|e| format!("{dest}: {e}"))?;
            remove_empty_parents(&to, &path);
        }
    }

    let pin_path = to.join("port/SUPER_PIN");
    let old_pin = fs::read_to_string(&pin_path).unwrap_or_default();
    let pin_changed = old_pin.trim() != commit;
    if pin_changed && !args.dry_run {
        fs::write(&pin_path, format!("{commit}\n")).map_err(|e| format!("port/SUPER_PIN: {e}"))?;
    }

    let verb = if args.dry_run { "would be " } else { "" };
    for (what, list) in [
        ("added", &changes.added),
        ("removed", &changes.removed),
        ("changed", &changes.changed),
    ] {
        for f in list.iter() {
            println!("{what:<8} {f}");
        }
    }
    println!(
        "{} {verb}added, {} {verb}removed, {} {verb}changed, {} unchanged, from {} at {}",
        changes.added.len(),
        changes.removed.len(),
        changes.changed.len(),
        changes.unchanged,
        from.display(),
        commit
    );
    if pin_changed {
        println!(
            "port/SUPER_PIN {verb}changed from {} to {commit}",
            if old_pin.trim().is_empty() {
                "nothing"
            } else {
                old_pin.trim()
            }
        );
    }
    if commit.ends_with("-dirty") {
        eprintln!(
            "warning: {} has uncommitted changes, which were imported",
            from.display()
        );
    }
    if !changes.added.is_empty() || !changes.removed.is_empty() || !changes.changed.is_empty() {
        println!(
            "Next: run `cargo xtask ztest --check` and `cargo xtask mdtest --check` \
             with SUPER built from {commit}, and update the pass lists."
        );
    }
    Ok(())
}

/// Removes the directories above `path`, up to `root`, that are empty.
fn remove_empty_parents(root: &Path, path: &Path) {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == root || fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::destination;

    #[test]
    fn destinations() {
        let d = |s| destination(s);
        assert_eq!(
            d("runtime/ztests/op/sort.yaml").as_deref(),
            Some("ztests/runtime/ztests/op/sort.yaml")
        );
        assert_eq!(d("ztests/x.yaml").as_deref(), Some("ztests/ztests/x.yaml"));
        assert_eq!(
            d("sio/parquetio/ztests/dns.parquet").as_deref(),
            Some("ztests/sio/parquetio/ztests/dns.parquet")
        );
        assert_eq!(
            d("testdata/babble.sup").as_deref(),
            Some("ztests/testdata/babble.sup")
        );
        assert_eq!(
            d("compiler/parser/valid.spq").as_deref(),
            Some("ztests/compiler/parser/valid.spq")
        );
        assert_eq!(d("book/book.toml").as_deref(), Some("book/book.toml"));
        assert_eq!(
            d("book/super-example/main.go").as_deref(),
            Some("book/super-example/main.go")
        );
        assert_eq!(d("runtime/ztests/ztest_test.go"), None);
        assert_eq!(d("compiler/parser/parser.peg"), None);
        assert_eq!(d("Makefile"), None);
        assert_eq!(d("ztests.yaml"), None);
        assert_eq!(d("myztests/x.yaml"), None);
    }
}
