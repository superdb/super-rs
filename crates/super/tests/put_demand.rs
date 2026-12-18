//! Put and rename over projected scans.  Put wraps a value that isn't a
//! record in an error, and rename wraps a record whose field it renames to
//! is already there, so the scan must load all of those values even when
//! the query needs few of their fields (see port/DIVERGENCES.md, "put and
//! rename over projected scans").  Go's scans load only the fields the
//! query needs, so its put reports `on:null` or a projected value (or
//! panics on a type-only one), and its rename misses the collision.
//!
//! Each query runs over a file and over the same file through `values
//! this`, which needs all of every value, so the scan loads them whole.
//! The results must be the same.  BSUP (column frames, small frames and
//! row frames) and Parquet take projections.  SUP and JSON are here too:
//! on main their readers load all of every value, but the JSON reader in
//! review takes projections.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

fn run(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_super"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), s)
}

/// Writes `input` (SUP) to `dir` as the files named in `files`, each
/// written by `super` with the arguments given.
fn write(dir: &Path, input: &str, files: &[(&str, &[&str])]) {
    fs::write(dir.join("in.sup"), input).unwrap();
    for (file, args) in files {
        let mut a = args.to_vec();
        a.extend(["-o", file, "in.sup"]);
        let (ok, out) = run(dir, &a);
        assert!(ok, "writing {file}: {out}");
    }
}

/// The files mixed values (records and others) are written as.
const MIXED: &[(&str, &[&str])] = &[
    ("cols.bsup", &["-f", "bsup"]),
    ("small.bsup", &["-f", "bsup", "-framecap", "2"]),
    ("rows.bsup", &["-f", "bsup", "-rows"]),
    ("in.json", &["-f", "json"]),
    ("copy.sup", &["-f", "sup"]),
];

/// Runs each of `queries` over each of `files` in `dir`, projected and
/// through `values this`, and returns the differences.
fn check(dir: &Path, files: &[&str], queries: &[String]) -> Vec<String> {
    let mut failures = Vec::new();
    for q in queries {
        for file in files {
            let projected = format!("from {file} | {q}");
            let whole = format!("from {file} | values this | {q}");
            let got = run(dir, &["-dynamic", "-s", "-c", &projected]);
            let want = run(dir, &["-dynamic", "-s", "-c", &whole]);
            if got != want {
                failures.push(format!(
                    "{projected}\n  projected: {got:?}\n  whole:     {want:?}"
                ));
            }
        }
    }
    failures
}

fn names<'a>(files: &[(&'a str, &[&str])]) -> Vec<&'a str> {
    files.iter().map(|(f, _)| *f).collect()
}

#[test]
fn put_and_rename_over_mixed_values() {
    let input = r#"{t:0,q:1}
[{y:"s"}]
{t:5,x:2,a:{x:1,y:2}}
{t:6,a:{x:3}}
7
"str"
{a:[1,2]}
map{"x":1}
null
"#;
    let queries: Vec<String> = [
        // Every record gets the field, not an error (on:null).
        "put x:=1 | values x",
        "put x:=1 | count()",
        "put a.b:=1 | values a.b",
        // The errors wrap the whole value, and count once each.
        "put t:=1 | count() by t | sort this",
        // A type-only projection of a value that isn't a record.
        "put t:=typeof(this) | count() by t | sort this",
        "put t:=typeof(this) | values t",
        // The type of a record a field is put into (Go loses it).
        "put a.z:=t | values typeof(a)",
        "put a.z:=t | values typeof(this)",
        // A field renamed to one that's already there.
        "rename x:=t | values x",
        "rename x:=t | count() by x | sort this",
        // Nested.
        "rename a.y:=a.x | values a.y",
        "rename a.y:=a.x | values typeof(a)",
        // Neither collides.
        "rename z:=t | values z",
        "put z:=t | rename w:=z | values w",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), input, MIXED);
    let failures = check(tmp.path(), &names(MIXED), &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Parquet holds records of one type, so the guard for values that aren't
/// records needs no data, and a rename collision is in every row.
#[test]
fn put_and_rename_over_parquet() {
    let input = "{t:1,x:2,a:{x:1,y:2}}\n{t:3,x:4,a:{x:3,y:5}}\n";
    let queries: Vec<String> = [
        "put z:=1 | values z",
        "put z:=1 | count()",
        "put z:=typeof(this) | values z",
        "rename x:=t | values x",
        "rename a.y:=a.x | values a.y",
        "rename z:=t | values z",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    let files: &[(&str, &[&str])] = &[("in.parquet", &["-f", "parquet"])];
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), input, files);
    let failures = check(tmp.path(), &names(files), &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A filter pushed into the scan skips frames by their zone maps (a file
/// of several concatenated BSUP files has several super frames), and the
/// frames it keeps still load all of a guarded value.  `-stats` shows
/// that frames were skipped.
#[test]
fn put_and_rename_with_pruning() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let parts = [
        "{t:1,q:1}\n[{y:\"a\"}]\n{t:2,x:5,a:{x:1,y:2}}\n",
        "{t:100,q:2}\n[{y:\"b\"}]\n{t:101,x:6,a:{x:3,y:4}}\n7\n",
        "{t:200,a:{x:5}}\nmap{\"x\":1}\n{t:201,q:3}\n",
    ];
    let mut whole = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let (sup, bsup) = (format!("p{i}.sup"), format!("p{i}.bsup"));
        fs::write(dir.join(&sup), part).unwrap();
        let (ok, out) = run(dir, &["-f", "bsup", "-o", &bsup, &sup]);
        assert!(ok, "writing {bsup}: {out}");
        whole.extend(fs::read(dir.join(&bsup)).unwrap());
    }
    fs::write(dir.join("parts.bsup"), whole).unwrap();
    let queries: Vec<String> = [
        "where t>=100 | put z:=1 | values z",
        "where t>=100 or is(this,<[{y:string}]>) | put z:=1 | values z",
        "where t>=100 | put z:=typeof(this) | values z",
        "where t>=100 | rename x:=t | values x",
        "where a.x>=3 | rename a.y:=a.x | values a.y",
        "where t>=200 | put a.b:=1 | values typeof(a)",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    let failures = check(dir, &["parts.bsup"], &queries);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let (ok, stats) = run(
        dir,
        &[
            "-dynamic",
            "-s",
            "-stats",
            "-c",
            "from parts.bsup | where t>=200 | put z:=1 | values z",
        ],
    );
    assert!(ok, "{stats}");
    assert!(
        !stats.contains("frames_skipped_meta_filter:0,"),
        "no frame skipped: {stats}"
    );
}

/// A small, seeded xorshift generator, so a failure can be reproduced
/// from the seed printed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

const FIELDS: &[&str] = &["a", "t", "x", "y"];

fn random_value(r: &mut Rng, depth: usize) -> String {
    let n = if depth > 1 { 4 } else { 8 };
    match r.below(n) {
        0 => format!("{}", r.below(5)),
        1 => format!("\"s{}\"", r.below(3)),
        2 => "null".to_string(),
        3 => format!("[{}]", random_value(r, depth + 1)),
        4 => format!("map{{\"{}\":{}}}", r.pick(FIELDS), r.below(3)),
        _ => {
            let mut fields = Vec::new();
            for f in FIELDS {
                if r.below(2) == 0 {
                    fields.push(format!("{f}:{}", random_value(r, depth + 1)));
                }
            }
            format!("{{{}}}", fields.join(","))
        }
    }
}

fn random_path(r: &mut Rng) -> String {
    if r.below(4) == 0 {
        format!("{}.{}", r.pick(FIELDS), r.pick(FIELDS))
    } else {
        r.pick(FIELDS).to_string()
    }
}

fn random_query(r: &mut Rng) -> String {
    let mut ops = Vec::new();
    for _ in 0..1 + r.below(2) {
        let lhs = random_path(r);
        ops.push(if r.below(2) == 0 {
            let rhs = match r.below(4) {
                0 => "1".to_string(),
                1 => "typeof(this)".to_string(),
                _ => random_path(r),
            };
            format!("put {lhs}:={rhs}")
        } else {
            // Rename's paths have the same parent.
            let (parent, _) = lhs.rsplit_once('.').unwrap_or(("", &lhs));
            let src = r.pick(FIELDS);
            let src = if parent.is_empty() {
                src.to_string()
            } else {
                format!("{parent}.{src}")
            };
            format!("rename {lhs}:={src}")
        });
    }
    let p = random_path(r);
    ops.push(match r.below(5) {
        0 => format!("values {p}"),
        1 => format!("count() by {p} | sort this"),
        2 => "count()".to_string(),
        // A nested path is left out: with typeof(this) upstream, typeof of
        // a key of a map gives an error, in Go too, without put.
        3 => format!("values typeof({})", r.pick(FIELDS)),
        _ => format!("values {{{p}}}"),
    });
    ops.join(" | ")
}

/// Random put and rename queries over random mixed values, projected and
/// whole, over BSUP and the other formats with mixed values.
#[test]
fn put_and_rename_random() {
    let seeds = superdb_testutil::scaled(6, 60);
    let queries_per_seed = superdb_testutil::scaled(25, 60);
    // PUT_DEMAND_SEED reruns a seed a failure printed.
    let (base, seeds) = match std::env::var("PUT_DEMAND_SEED") {
        Ok(s) => (s.parse::<u64>().expect("PUT_DEMAND_SEED"), 1),
        Err(_) => (
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64,
            seeds,
        ),
    };
    let mut failures = Vec::new();
    for i in 0..seeds {
        let seed = if seeds == 1 {
            base
        } else {
            (base ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1
        };
        let mut r = Rng(seed);
        let input: Vec<String> = (0..2 + r.below(10))
            .map(|_| random_value(&mut r, 0))
            .collect();
        let queries: Vec<String> = (0..queries_per_seed)
            .map(|_| random_query(&mut r))
            .collect();
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &(input.join("\n") + "\n"), MIXED);
        for f in check(tmp.path(), &names(MIXED), &queries) {
            failures.push(format!("seed {seed}, input:\n{}\n{f}", input.join("\n")));
        }
        if failures.len() > 5 {
            break;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
