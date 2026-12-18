//! Pruning never changes a query's results: a filter pushed into a scan
//! of a BSUP file, which skips frames by their zone maps (the meta
//! filter) and by their strings (the search filter), gives what the same
//! filter gives over the file read in full.  `head` before the filter
//! (a `search`, which holds comparisons as well as keyword and regexp
//! searches) keeps it out of the scan, so that query reads every frame.
//!
//! The values are random records whose fields mix types, including those
//! zone maps don't bound (bools, nulls, type values), named types, and
//! strings with case variants outside ASCII (the long s, the Kelvin sign).
//! Each file is several small BSUP files concatenated (`super` writes a
//! frame for each batch of values it reads, so a small file has one), so
//! it has several super frames of a few values each, whose values must
//! come back in the order of the file.  The filters are random
//! comparisons, `in`, keyword and regexp searches, and their `and`s and
//! `or`s.  With `$SUPER_TEST_SCALE=full`, many more cases run.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

/// A small deterministic random number generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

/// Values of every kind a field may hold, as SUP.  The named types are
/// declared in the input's first line.
const VALUES: &[&str] = &[
    "0",
    "1",
    "2",
    "5",
    "7",
    "-3",
    "2.5",
    "1e3",
    "3::uint8",
    "9::uint64",
    "true",
    "false",
    "null",
    "<int64>",
    "<string>",
    "5::foo",
    "\"st\"::bar",
    "\"st\"",
    "\"ST\"",
    "\"\u{17f}t\"",
    "\"x\u{17f}ty\"",
    "\"\u{212a}ey\"",
    "\"key\"",
    "\"ab\"",
    "\"abc\"",
    "\"z\"",
    "\"\"",
    "10.0.0.1",
    "10.0.0.0/8",
    "1h",
    "2020-01-01T00:00:00Z",
    "[1,2]",
    "{a:1}",
];

/// The literals the filters compare with.
const LITERALS: &[&str] = &[
    "0",
    "1",
    "2",
    "5",
    "-3",
    "2.5",
    "1000.",
    "true",
    "false",
    "null",
    "<int64>",
    "\"st\"",
    "\"ab\"",
    "\"key\"",
    "\"\u{17f}t\"",
    "10.0.0.1",
    "1h",
    "2020-01-01T00:00:00Z",
];

const FIELDS: &[&str] = &["x", "y", "r.z"];

/// The search terms of keyword and regexp searches.
const TERMS: &[&str] = &["st", "ST", "key", "KEY", "ab", "ey", "\u{17f}t", "zz", "t"];

/// A random record of `x`, `y` and `r.z`, each sometimes missing.
fn record(rng: &mut Rng) -> String {
    let mut fields = Vec::new();
    for f in ["x", "y"] {
        if rng.below(6) != 0 {
            fields.push(format!("{f}:{}", rng.pick(VALUES)));
        }
    }
    if rng.below(3) != 0 {
        fields.push(format!("r:{{z:{}}}", rng.pick(VALUES)));
    }
    format!("{{{}}}", fields.join(","))
}

/// A random filter of at most `depth` levels of `and` and `or`.
fn filter(rng: &mut Rng, depth: usize) -> String {
    if depth > 0 && rng.below(3) == 0 {
        let op = if rng.below(2) == 0 { "and" } else { "or" };
        return format!(
            "({} {op} {})",
            filter(rng, depth - 1),
            filter(rng, depth - 1)
        );
    }
    let field = rng.pick(FIELDS);
    match rng.below(10) {
        0..=4 => {
            let op = rng.pick(&["==", "<", "<=", ">", ">="]);
            let lit = rng.pick(LITERALS);
            if rng.below(4) == 0 {
                format!("{lit} {op} {field}")
            } else {
                format!("{field} {op} {lit}")
            }
        }
        5 => {
            let n = rng.below(3) + 1;
            let lits: Vec<&str> = (0..n).map(|_| rng.pick(LITERALS)).collect();
            format!("{field} in [{}]", lits.join(","))
        }
        6 | 7 => format!("\"{}\"", rng.pick(TERMS)),
        8 => format!("/{}/", rng.pick(TERMS)),
        _ => format!("/(?i){}/", rng.pick(TERMS)),
    }
}

fn run(bin: &Path, dir: &Path, args: &[&str]) -> String {
    let out = Command::new(bin)
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

#[test]
fn pruning_matches_full_scan() {
    let rust = Path::new(env!("CARGO_BIN_EXE_super"));
    let (files, filters) = superdb_testutil::scaled((8, 60), (80, 300));
    let mut rng = Rng(0x5eed_0fa1_1f12);
    let mut failures = Vec::new();
    for case in 0..files {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // Parts written separately and concatenated, so the file has a
        // super frame for each.
        let parts = rng.below(6) + 3;
        let mut all = Vec::new();
        for part in 0..parts {
            let mut input = String::from("type foo=int64 type bar=string\n");
            for _ in 0..rng.below(5) + 1 {
                input += &record(&mut rng);
                input += "\n";
            }
            let src = format!("part{part}.sup");
            fs::write(dir.join(&src), &input).unwrap();
            let cap = (rng.below(4) + 1).to_string();
            let out = format!("part{part}.bsup");
            let msg = run(
                rust,
                dir,
                &["-framecap", &cap, "-o", &out, "-c", &format!("from {src}")],
            );
            assert!(msg.is_empty(), "case {case}: writing {src}: {msg}\n{input}");
            all.extend(fs::read(dir.join(&out)).unwrap());
        }
        fs::write(dir.join("all.bsup"), all).unwrap();
        for _ in 0..filters {
            let f = filter(&mut rng, 2);
            for file in ["part0.bsup", "all.bsup"] {
                let pruned = format!("from {file} | search {f}");
                let full = format!("from {file} | head 1000000 | search {f}");
                let got = run(rust, dir, &["-dynamic", "-s", "-c", &pruned]);
                let want = run(rust, dir, &["-dynamic", "-s", "-c", &full]);
                if got != want {
                    let inputs: Vec<String> = (0..parts)
                        .map(|p| fs::read_to_string(dir.join(format!("part{p}.sup"))).unwrap())
                        .collect();
                    failures.push(format!(
                        "case {case}: {pruned}\n  pruned: {got:?}\n  full:   {want:?}\n  input:\n{}",
                        inputs.join("---\n")
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures; the first:\n{}",
        failures.len(),
        failures.first().unwrap()
    );
}
