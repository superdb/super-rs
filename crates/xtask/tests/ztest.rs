//! The runner's own tests, including the negative control PORT.md
//! requires: fixtures with deliberately wrong expected output, which the
//! runner must report as failing.
//!
//! The tree in testdata/tree runs against testdata/bin/super, a stand-in
//! that copies stdin to stdout, so these tests need no real super.  The
//! tree in testdata/real runs against $SUPER when it's set.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use xtask::runner::{self, Config, Outcome};
use xtask::ztest::ExternalSuper;

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testdata")
}

fn run_tree(root: &Path, super_bin: &Path) -> Vec<(String, Outcome)> {
    let cases = runner::load(root).unwrap();
    let spq = ExternalSuper {
        super_path: super_bin.to_path_buf(),
        env: vec![],
    };
    let cfg = Config {
        spq: &spq,
        script_path: super_bin.parent().unwrap().display().to_string(),
        jobs: 4,
        timeout: Duration::from_secs(60),
        ztest_tag: String::new(),
    };
    let refs: Vec<_> = cases.iter().collect();
    let outcomes = runner::run_all(&refs, &Default::default(), &cfg, &|_, _| {});
    cases.into_iter().map(|c| c.id).zip(outcomes).collect()
}

fn fail_msg(o: &Outcome) -> &str {
    match o {
        Outcome::Fail(m) => m,
        o => panic!("expected a failure, got {o:?}"),
    }
}

#[test]
fn negative_control() {
    let results = run_tree(&testdata().join("tree"), &testdata().join("bin/super"));
    let ids: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "ztests/pass.yaml",
            "ztests/spq.yaml/1",
            "ztests/spq.yaml/2",
            "ztests/spq.yaml/3",
            "ztests/spq.yaml/4",
            "ztests/spq.yaml/5",
            "ztests/wrong.yaml",
        ]
    );
    let get = |id: &str| &results.iter().find(|(i, _)| i == id).unwrap().1;
    assert_eq!(*get("ztests/pass.yaml"), Outcome::Pass);
    assert_eq!(*get("ztests/spq.yaml/1"), Outcome::Pass);
    assert_eq!(*get("ztests/spq.yaml/3"), Outcome::Skip("not today".into()));
    assert_eq!(*get("ztests/spq.yaml/4"), Outcome::Pass);

    // The deliberately wrong expectations fail, with a diff.
    let msg = fail_msg(get("ztests/wrong.yaml"));
    assert!(
        msg.contains("wrong.yaml:1: expected and actual stdout differ"),
        "{msg}"
    );
    assert!(msg.contains("-deliberately wrong\n+actual\n"), "{msg}");
    let msg = fail_msg(get("ztests/spq.yaml/2"));
    assert!(
        msg.contains("spq.yaml:10: expected and actual output differ"),
        "{msg}"
    );
    assert!(msg.contains("-b\n+a\n"), "{msg}");
    let msg = fail_msg(get("ztests/spq.yaml/5"));
    assert!(msg.contains("expected and actual error differ"), "{msg}");
    assert!(
        msg.contains("-deliberately wrong\n+query failed\n"),
        "{msg}"
    );
}

/// The negative control against a real super, when $SUPER is set.
#[test]
fn negative_control_real_super() {
    let Some(super_bin) = std::env::var_os("SUPER") else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let results = run_tree(&testdata().join("real"), Path::new(&super_bin));
    assert_eq!(results[0], ("ztests/values.yaml/1".into(), Outcome::Pass));
    let msg = fail_msg(&results[1].1);
    assert!(msg.contains("-2\n+1\n"), "{msg}");
    let msg = fail_msg(&results[2].1);
    assert!(msg.contains("expected and actual error differ"), "{msg}");
    assert!(msg.contains("-deliberately wrong error\n"), "{msg}");
}

struct Cli {
    dir: tempfile::TempDir,
}

impl Cli {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("pin"), "0000\n").unwrap();
        Cli { dir }
    }

    fn pass_list(&self) -> PathBuf {
        self.dir.path().join("pass")
    }

    fn skip_list(&self) -> PathBuf {
        self.dir.path().join("skip")
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out: Output = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg("ztest")
            .arg("--super-src")
            .arg(testdata().join("tree"))
            .arg("--super")
            .arg(testdata().join("bin/super"))
            .arg("--pass-list")
            .arg(self.pass_list())
            .arg("--skip-list")
            .arg(self.skip_list())
            .arg("--pin")
            .arg(self.dir.path().join("pin"))
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }
}

#[test]
fn cli_run_fails_on_failures() {
    let cli = Cli::new();
    let (code, stdout, stderr) = cli.run(&[]);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains("--- FAIL: ztests/wrong.yaml\n"), "{stdout}");
    assert!(stdout.contains("--- FAIL: ztests/spq.yaml/2\n"), "{stdout}");
    assert!(stdout.contains("--- FAIL: ztests/spq.yaml/5\n"), "{stdout}");
    assert!(
        stdout.contains(
            "3 passed, 3 failed, 1 skipped by the test, 0 skipped by the skip list, of 7 tests"
        ),
        "{stdout}"
    );
    assert!(stderr.contains("not the pinned commit 0000"), "{stderr}");

    let (code, stdout, _) = cli.run(&["pass"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("1 passed, 0 failed"), "{stdout}");
}

#[test]
fn cli_update_check_report() {
    let cli = Cli::new();
    // --update adds exactly the passing tests.
    let (code, stdout, _) = cli.run(&["--update"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("update: added 3 tests"), "{stdout}");
    let pass = fs::read_to_string(cli.pass_list()).unwrap();
    let ids: Vec<&str> = pass.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        ids,
        ["ztests/pass.yaml", "ztests/spq.yaml/1", "ztests/spq.yaml/4"]
    );
    let (_, stdout, _) = cli.run(&["--update"]);
    assert!(stdout.contains("update: no new passing tests"), "{stdout}");

    // --check passes when every pass-listed test passes...
    let (code, stdout, _) = cli.run(&["--check"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("check: all 3 pass-listed tests passed"),
        "{stdout}"
    );

    // ...and fails when one fails or doesn't exist.
    fs::write(
        cli.pass_list(),
        format!("{pass}ztests/wrong.yaml\nztests/gone.yaml\n"),
    )
    .unwrap();
    let (code, stdout, _) = cli.run(&["--check"]);
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stdout.contains("check: 2 pass-listed tests failed"),
        "{stdout}"
    );
    assert!(stdout.contains("ztests/wrong.yaml (failed)"), "{stdout}");
    assert!(stdout.contains("ztests/gone.yaml (not a test"), "{stdout}");
    assert!(stdout.contains("-deliberately wrong\n+actual"), "{stdout}");

    // The skip list keeps a test from running.
    fs::write(cli.pass_list(), &pass).unwrap();
    fs::write(cli.skip_list(), "ztests/wrong.yaml # known bad\n").unwrap();
    let (code, stdout, _) = cli.run(&["--report"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("\nztests                                         3/7\n"),
        "{stdout}"
    );
    assert!(stdout.contains("1 skipped by the skip list"), "{stdout}");
    assert!(!stdout.contains("FAIL: ztests/wrong.yaml"), "{stdout}");

    // A test on both lists is an error.
    fs::write(cli.skip_list(), "ztests/pass.yaml # contradiction\n").unwrap();
    let (code, _, stderr) = cli.run(&[]);
    assert_eq!(code, 2);
    assert!(
        stderr.contains("on both the pass and skip lists"),
        "{stderr}"
    );
}
