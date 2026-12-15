//! Stamps `super -version` with the version of the source it's built
//! from, as Go's Makefile does (`git describe --tags --dirty --always`
//! passed with `-ldflags -X`), or with no tag to describe from, the
//! crate's version followed by `-g` and git's output (e.g.,
//! `v0.1.0-gd62ea0a-dirty`).  `SUPER_VERSION`, if set, overrides it.
//! Without git, the version is "unknown", Go's last fallback.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=SUPER_VERSION");
    let version = match std::env::var("SUPER_VERSION") {
        Ok(v) => v,
        Err(_) => match git(&["describe", "--tags", "--dirty", "--always"]) {
            // With no tag to describe from, git gives just the commit
            // (and "-dirty"), so start from the crate's version instead,
            // in describe's form.
            Some(v) if git(&["describe", "--tags", "--abbrev=0"]).is_none() => {
                format!("v{}-g{v}", env!("CARGO_PKG_VERSION"))
            }
            Some(v) => v,
            None => "unknown".to_string(),
        },
    };
    println!("cargo:rustc-env=SUPER_BUILD_VERSION={version}");
    // Rebuild when the commit or the index changes.  (An edit to a
    // tracked file that isn't staged doesn't trigger a rebuild, so
    // "-dirty" can lag until the next commit or `git add`.)
    for (arg, files) in [
        ("--git-dir", &["HEAD", "index"][..]),
        ("--git-common-dir", &["refs/tags", "packed-refs"][..]),
    ] {
        if let Some(dir) = git(&["rev-parse", arg]) {
            for f in files {
                println!("cargo:rerun-if-changed={dir}/{f}");
            }
        }
    }
}

/// The trimmed output of git with `args`, run in this crate's directory,
/// or `None` if git fails.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        return None;
    }
    // A relative git dir is relative to the directory git ran in.
    if (args.contains(&"--git-dir") || args.contains(&"--git-common-dir")) && !s.starts_with('/') {
        return Some(format!("{}/{s}", env!("CARGO_MANIFEST_DIR")));
    }
    Some(s)
}
