//! Finding, selecting and running the ztests of a super tree, and the
//! pass and skip lists.
//!
//! Discovery follows Go's `findZTests` and `ztest.Load` in super's
//! `spq_test.go` and `ztest/ztest.go`: every `*.yaml` file whose path
//! relative to the root matches `.*ztests/.*\.yaml$`, skipping hidden
//! directories.  Go names each test `<file>/<line>`; this runner names it
//! by a stable id instead (see [`Case::id`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::ztest::{self, SpqRunner, Style, ZTest};

/// One test: a document in a ztest YAML file, or a file that failed to
/// load (which Go reports as one failing test).
#[derive(Debug)]
pub struct Case {
    /// The stable test id: the YAML file's path relative to the super
    /// root (with `/` separators), followed by `/<n>`, the 1-based index
    /// of the document, when the file holds several tests.
    pub id: String,
    /// The YAML file's path relative to the root.
    pub rel: String,
    pub path: PathBuf,
    pub test: Result<ZTest, String>,
}

impl Case {
    /// The report group: the path up to and including its first
    /// `ztests` directory, e.g. `runtime/ztests`.
    pub fn group(&self) -> &str {
        group_of(&self.rel)
    }
}

pub fn group_of(rel: &str) -> &str {
    let mut end = 0;
    for comp in rel.split('/') {
        end += comp.len();
        if comp == "ztests" {
            return &rel[..end];
        }
        end += 1;
    }
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

/// Finds the ztest YAML files under `root`, sorted by relative path.
pub fn find_ztest_files(root: &Path) -> io::Result<Vec<String>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // symlink_metadata, like Go's filepath.Walk: links aren't
            // followed.
            let ft = entry.file_type()?;
            if ft.is_dir() {
                // Skip hidden directories (e.g., .git and .worktrees).
                if !name.starts_with('.') {
                    walk(root, &entry.path(), out)?;
                }
            } else if name.ends_with(".yaml") {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .expect("under root")
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                // Go's pattern .*ztests/.*\.yaml$.
                if rel.contains("ztests/") {
                    out.push(rel);
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

/// Loads every test under `root`.
pub fn load(root: &Path) -> io::Result<Vec<Case>> {
    let mut cases = Vec::new();
    for rel in find_ztest_files(root)? {
        let path = root.join(&rel);
        match ztest::from_yaml_file(&path) {
            Err(e) => cases.push(Case {
                id: rel.clone(),
                rel,
                path,
                test: Err(e),
            }),
            Ok(zs) => {
                let several = zs.len() > 1;
                for (i, z) in zs.into_iter().enumerate() {
                    let id = if several {
                        format!("{}/{}", rel, i + 1)
                    } else {
                        rel.clone()
                    };
                    cases.push(Case {
                        id,
                        rel: rel.clone(),
                        path: path.clone(),
                        test: Ok(z),
                    });
                }
            }
        }
    }
    Ok(cases)
}

/// A test filter: a glob if it contains `*` or `?` (where `*` also
/// matches `/`), matched against the whole id, or else a substring of
/// the id.
pub fn matches_filter(filter: &str, id: &str) -> bool {
    if filter.contains(['*', '?']) {
        glob_match(filter.as_bytes(), id.as_bytes())
    } else {
        id.contains(filter)
    }
}

fn glob_match(p: &[u8], s: &[u8]) -> bool {
    // Iterative wildcard matching with backtracking to the last '*'.
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, si));
            pi += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

/// The outcome of one test.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Pass,
    Fail(String),
    /// Skipped by the test's own `skip` or `tag` field.
    Skip(String),
    /// Skipped by the skip list.
    SkipListed(String),
}

/// How to run tests.
pub struct Config<'a> {
    pub spq: &'a dyn SpqRunner,
    /// Directories put first on `PATH` for script tests (Go's
    /// `ZTEST_PATH`), `:`-separated.
    pub script_path: String,
    pub jobs: usize,
    pub timeout: Duration,
    /// The value of `ZTEST_TAG`.
    pub ztest_tag: String,
}

/// Runs one test (Go's `ZTest.Run`, without the skip check).
pub fn run_case(case: &Case, cfg: &Config) -> Outcome {
    let z = match &case.test {
        Err(e) => return Outcome::Fail(format!("{}: {}", case.rel, e)),
        Ok(z) => z,
    };
    if let Some(reason) = z.should_skip(&cfg.ztest_tag) {
        return Outcome::Skip(reason);
    }
    let res = match z.style() {
        Style::Spq => z.run_spq(cfg.spq, cfg.timeout),
        Style::Script => match tempfile::Builder::new().prefix("ztest").tempdir() {
            Err(e) => Err(e.to_string()),
            Ok(tmp) => {
                let test_dir = case.path.parent().expect("file has a parent");
                z.run_script(&cfg.script_path, test_dir, tmp.path(), cfg.timeout)
            }
        },
    };
    match res {
        Ok(()) => Outcome::Pass,
        // Lead with the file and line so errors are navigable in editors.
        Err(e) => Outcome::Fail(format!("{}:{}: {}", case.path.display(), z.line, e)),
    }
}

/// Runs `cases` on `cfg.jobs` threads, except those in `skip`, and
/// returns their outcomes in order.  `progress` is called after each
/// test finishes.
pub fn run_all(
    cases: &[&Case],
    skip: &BTreeMap<String, String>,
    cfg: &Config,
    progress: &(dyn Fn(&Case, &Outcome) + Sync),
) -> Vec<Outcome> {
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
    thread::scope(|s| {
        for _ in 0..cfg.jobs.max(1) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(i) else { break };
                    let outcome = match skip.get(&case.id) {
                        Some(reason) => Outcome::SkipListed(reason.clone()),
                        None => run_case(case, cfg),
                    };
                    progress(case, &outcome);
                    *results[i].lock().unwrap() = Some(outcome);
                }
            });
        }
    });
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap().expect("every case ran"))
        .collect()
}

/// Reads a pass list: one test id per line.  Blank lines and lines
/// starting with `#` are ignored.  A missing file is an empty list.
pub fn read_pass_list(path: &Path) -> Result<BTreeSet<String>, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let mut ids = BTreeSet::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains(char::is_whitespace) {
            return Err(format!(
                "{}:{}: a pass list line holds only a test id",
                path.display(),
                n + 1
            ));
        }
        if !ids.insert(line.to_string()) {
            return Err(format!(
                "{}:{}: duplicate id {}",
                path.display(),
                n + 1,
                line
            ));
        }
    }
    Ok(ids)
}

/// Reads a skip list: lines of the form `<id> # <reason>`.  Every entry
/// needs a reason.  Blank lines and lines starting with `#` are ignored.
pub fn read_skip_list(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let mut skips = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let err = |msg: &str| format!("{}:{}: {}", path.display(), n + 1, msg);
        let Some((id, reason)) = line.split_once('#') else {
            return Err(err("a skip list entry needs a reason after #"));
        };
        let (id, reason) = (id.trim(), reason.trim());
        if id.is_empty() || id.contains(char::is_whitespace) {
            return Err(err("malformed test id"));
        }
        if reason.is_empty() {
            return Err(err("a skip list entry needs a reason after #"));
        }
        if skips.insert(id.to_string(), reason.to_string()).is_some() {
            return Err(err(&format!("duplicate id {id}")));
        }
    }
    Ok(skips)
}

const PASS_LIST_HEADER: &str = "\
# Ztests the Rust port passes: one test id per line, sorted.
# `cargo xtask ztest --check` fails if any of them fails, and
# `cargo xtask ztest --update` adds the tests that newly pass.
";

/// Writes a pass list, sorted, with a header comment.
pub fn write_pass_list(path: &Path, ids: &BTreeSet<String>) -> io::Result<()> {
    let mut s = String::from(PASS_LIST_HEADER);
    for id in ids {
        s.push_str(id);
        s.push('\n');
    }
    fs::write(path, s)
}

/// Pass counts by report group: group → (passed, total).
pub fn report(cases: &[&Case], outcomes: &[Outcome]) -> BTreeMap<String, (usize, usize)> {
    let mut groups: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (case, outcome) in cases.iter().zip(outcomes) {
        let g = groups.entry(case.group().to_string()).or_default();
        g.1 += 1;
        if *outcome == Outcome::Pass {
            g.0 += 1;
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups() {
        assert_eq!(group_of("runtime/ztests/op/x.yaml"), "runtime/ztests");
        assert_eq!(group_of("ztests/x.yaml"), "ztests");
        assert_eq!(group_of("a/b/ztests/x.yaml"), "a/b/ztests");
        assert_eq!(group_of("myztests/x.yaml"), "myztests");
        assert_eq!(group_of("a/myztests/x.yaml"), "a/myztests");
    }

    #[test]
    fn filters() {
        assert!(matches_filter("op/sort", "runtime/ztests/op/sort.yaml"));
        assert!(!matches_filter("op/sorts", "runtime/ztests/op/sort.yaml"));
        assert!(matches_filter(
            "runtime/*/sort.yaml",
            "runtime/ztests/op/sort.yaml"
        ));
        assert!(matches_filter("*.yaml/?", "a/ztests/b.yaml/2"));
        assert!(!matches_filter("*.yaml/?", "a/ztests/b.yaml/12"));
        assert!(!matches_filter("runtime/*", "sio/ztests/runtime/x.yaml"));
    }

    #[test]
    fn lists() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("skip");
        fs::write(&p, "# header\n\na/ztests/x.yaml # flaky # really\n").unwrap();
        let skips = read_skip_list(&p).unwrap();
        assert_eq!(skips["a/ztests/x.yaml"], "flaky # really");
        fs::write(&p, "a/ztests/x.yaml\n").unwrap();
        assert!(read_skip_list(&p).is_err());
        fs::write(&p, "a/ztests/x.yaml #   \n").unwrap();
        assert!(read_skip_list(&p).is_err());

        let p = dir.path().join("pass");
        assert!(read_pass_list(&p).unwrap().is_empty());
        let ids: BTreeSet<String> = ["b".to_string(), "a".to_string()].into();
        write_pass_list(&p, &ids).unwrap();
        assert_eq!(read_pass_list(&p).unwrap(), ids);
        fs::write(&p, "a\na\n").unwrap();
        assert!(read_pass_list(&p).is_err());
    }
}
