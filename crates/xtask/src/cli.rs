//! The `cargo xtask` command line.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};

use crate::runner::{self, Case, Config, Outcome};
use crate::ztest::ExternalSuper;

#[derive(Parser)]
#[command(name = "cargo xtask", about = "Developer tasks for the super port")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the ztests of a super tree against a super binary.
    Ztest(ZtestArgs),
}

#[derive(Args)]
struct ZtestArgs {
    /// Run only tests whose id contains FILTER, or matches it as a glob
    /// if it has * or ?.  Ids are paths relative to the super tree,
    /// plus /N (the test's 1-based index) in files with several tests.
    filters: Vec<String>,
    /// Root of the super source tree.  [default: $SUPER_SRC, else
    /// ~/repo/super-pin]
    #[arg(long, value_name = "DIR")]
    super_src: Option<PathBuf>,
    /// The super binary to test.  Script tests run with its directory
    /// first on PATH.  [default: $SUPER]
    #[arg(long = "super", value_name = "PATH")]
    super_bin: Option<PathBuf>,
    /// More directories for script tests' PATH, after the super binary's
    /// (e.g. one holding rustfs), separated by ':'.
    #[arg(long, value_name = "DIRS")]
    path: Option<String>,
    /// Number of tests to run in parallel.  [default: number of CPUs]
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Per-test timeout in seconds.
    #[arg(long, default_value_t = 60)]
    timeout: u64,
    /// Fail if any test on the pass list fails (or no longer exists).
    #[arg(long)]
    check: bool,
    /// Add tests that pass and aren't on the pass list to it.
    #[arg(long)]
    update: bool,
    /// Print pass counts by ztests directory.
    #[arg(long)]
    report: bool,
    /// List the selected test ids without running them.
    #[arg(long)]
    list: bool,
    /// Run SPQ tests with SUPER_FUSEINPUT=1, as Go's TestSPQ/fuseinput
    /// does.
    #[arg(long)]
    fuse_input: bool,
    /// Don't print failure details, only failing ids.
    #[arg(short, long)]
    quiet: bool,
    /// The pass list.  [default: port/ztests.pass]
    #[arg(long, value_name = "FILE")]
    pass_list: Option<PathBuf>,
    /// The skip list.  [default: port/ztests.skip]
    #[arg(long, value_name = "FILE")]
    skip_list: Option<PathBuf>,
    /// The file holding the pinned super commit.  [default:
    /// port/SUPER_PIN]
    #[arg(long, value_name = "FILE")]
    pin: Option<PathBuf>,
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Ztest(args) => ztest(args),
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::from(2)
        }
    }
}

/// The workspace's `port` directory.
fn port_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../port")
}

fn ztest(args: ZtestArgs) -> Result<ExitCode, String> {
    let root = match args.super_src.clone() {
        Some(p) => p,
        None => match std::env::var_os("SUPER_SRC") {
            Some(p) => p.into(),
            None => Path::new(&std::env::var("HOME").map_err(|_| "HOME not set")?)
                .join("repo/super-pin"),
        },
    };
    if !root.is_dir() {
        return Err(format!("super tree {} is not a directory", root.display()));
    }
    let pin_path = args
        .pin
        .clone()
        .unwrap_or_else(|| port_dir().join("SUPER_PIN"));
    check_pin(&root, &pin_path);

    let cases = runner::load(&root).map_err(|e| format!("{}: {}", root.display(), e))?;
    let selected: Vec<&Case> = cases
        .iter()
        .filter(|c| {
            args.filters.is_empty()
                || args
                    .filters
                    .iter()
                    .any(|f| runner::matches_filter(f, &c.id))
        })
        .collect();
    if args.list {
        for c in &selected {
            println!("{}", c.id);
        }
        return Ok(ExitCode::SUCCESS);
    }

    let pass_path = args
        .pass_list
        .clone()
        .unwrap_or_else(|| port_dir().join("ztests.pass"));
    let skip_path = args
        .skip_list
        .clone()
        .unwrap_or_else(|| port_dir().join("ztests.skip"));
    let pass = runner::read_pass_list(&pass_path)?;
    let skip = runner::read_skip_list(&skip_path)?;
    if let Some(id) = pass.iter().find(|id| skip.contains_key(*id)) {
        return Err(format!("{id} is on both the pass and skip lists"));
    }
    let all_ids: BTreeSet<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    for id in skip.keys().filter(|id| !all_ids.contains(id.as_str())) {
        eprintln!(
            "warning: skip list entry {id} is not a test in {}",
            root.display()
        );
    }
    if args.update && args.fuse_input {
        return Err("--update can't be used with --fuse-input".into());
    }

    let super_bin = match args
        .super_bin
        .clone()
        .or_else(|| std::env::var_os("SUPER").map(Into::into))
    {
        Some(p) => p,
        None => return Err("no super binary: use --super or set SUPER".into()),
    };
    let super_bin = super_bin
        .canonicalize()
        .map_err(|e| format!("{}: {}", super_bin.display(), e))?;
    if super_bin.file_name().is_some_and(|n| n != "super") {
        eprintln!(
            "warning: script tests run `super` from PATH, but the binary is named {}",
            super_bin.display()
        );
    }
    let mut script_path = super_bin
        .parent()
        .expect("binary has a parent")
        .display()
        .to_string();
    if let Some(p) = &args.path {
        script_path.push(':');
        script_path.push_str(p);
    }
    let spq = ExternalSuper {
        super_path: super_bin,
        env: if args.fuse_input {
            vec![("SUPER_FUSEINPUT".into(), "1".into())]
        } else {
            vec![]
        },
    };
    let cfg = Config {
        spq: &spq,
        script_path,
        jobs: args
            .jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get())),
        timeout: Duration::from_secs(args.timeout),
        ztest_tag: std::env::var("ZTEST_TAG").unwrap_or_default(),
    };

    let start = Instant::now();
    let total = selected.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let progress = |_: &Case, _: &Outcome| {
        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_multiple_of(100) || n == total {
            eprint!("\r{n}/{total} ");
            let _ = std::io::stderr().flush();
        }
    };
    let outcomes = runner::run_all(&selected, &skip, &cfg, &progress);
    eprintln!();
    let elapsed = start.elapsed();

    let (mut passed, mut failed, mut skipped, mut listed) = (0, 0, 0, 0);
    for (case, outcome) in selected.iter().zip(&outcomes) {
        match outcome {
            Outcome::Pass => passed += 1,
            Outcome::Skip(_) => skipped += 1,
            Outcome::SkipListed(_) => listed += 1,
            Outcome::Fail(msg) => {
                failed += 1;
                // With --check, details matter only for pass-listed tests.
                let show = !args.quiet && (!args.check || pass.contains(&case.id));
                if show {
                    println!("--- FAIL: {}\n{}\n", case.id, msg.trim_end());
                } else if !args.check {
                    println!("--- FAIL: {}", case.id);
                }
            }
        }
    }

    if args.report {
        println!("{:<40} {:>9}", "directory", "passed");
        for (group, (p, t)) in runner::report(&selected, &outcomes) {
            println!("{:<40} {:>9}", group, format!("{p}/{t}"));
        }
    }
    println!(
        "{passed} passed, {failed} failed, {skipped} skipped by the test, \
         {listed} skipped by the skip list, of {total} tests in {:.1}s",
        elapsed.as_secs_f64()
    );

    let mut code = if failed > 0 && !args.check && !args.update && !args.report {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };

    if args.check {
        let mut bad = Vec::new();
        for (case, outcome) in selected.iter().zip(&outcomes) {
            if pass.contains(&case.id) && matches!(outcome, Outcome::Fail(_)) {
                bad.push(format!("{} (failed)", case.id));
            }
        }
        if args.filters.is_empty() {
            for id in pass.iter().filter(|id| !all_ids.contains(id.as_str())) {
                bad.push(format!("{id} (not a test in the super tree)"));
            }
        }
        let checked = selected.iter().filter(|c| pass.contains(&c.id)).count();
        if bad.is_empty() {
            println!("check: all {checked} pass-listed tests passed");
        } else {
            println!("check: {} pass-listed tests failed:", bad.len());
            for b in &bad {
                println!("  {b}");
            }
            code = ExitCode::FAILURE;
        }
    }

    if args.update {
        let mut new_pass = pass.clone();
        let mut added = Vec::new();
        for (case, outcome) in selected.iter().zip(&outcomes) {
            if *outcome == Outcome::Pass && new_pass.insert(case.id.clone()) {
                added.push(case.id.as_str());
            }
        }
        if added.is_empty() {
            println!("update: no new passing tests");
        } else {
            runner::write_pass_list(&pass_path, &new_pass)
                .map_err(|e| format!("{}: {}", pass_path.display(), e))?;
            println!(
                "update: added {} tests to {}",
                added.len(),
                pass_path.display()
            );
            for id in added {
                println!("  {id}");
            }
        }
    }
    Ok(code)
}

/// Warns if the super tree isn't at the pinned commit.
fn check_pin(root: &Path, pin_path: &Path) {
    let pin = match std::fs::read_to_string(pin_path) {
        Ok(s) => s.trim().to_string(),
        Err(e) => {
            eprintln!("warning: {}: {}", pin_path.display(), e);
            return;
        }
    };
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output();
    match head {
        Ok(out) if out.status.success() => {
            let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if head != pin {
                eprintln!(
                    "warning: {} is at {}, not the pinned commit {}",
                    root.display(),
                    head,
                    pin
                );
            }
        }
        _ => eprintln!(
            "warning: can't get the commit of {} to check it against the pin {}",
            root.display(),
            pin
        ),
    }
}
