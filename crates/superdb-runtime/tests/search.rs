//! Search and pattern matching on the Rust runtime, checked against Go's
//! `super` on random nested values: `search` with keyword, quoted, glob,
//! regexp, number, IP, net, time and duration terms; `grep`; `~` and
//! `like`, which compile to regexp and string matches; and match
//! expressions with the type assertions of their cases.
//!
//! The values mix strings with Unicode case variants (the Kelvin sign,
//! the long s, dotted and dotless i, sigmas), strings that look like
//! numbers, IPs and times, strings with regexp metacharacters, and every
//! primitive type, nested in records, arrays, sets, maps, unions,
//! options, errors and named types.  Inputs are hundreds of rows, so they
//! run in several batches, and a batch's vectors mix types.
//!
//! Every query is compiled by Go (`super compile`, as the ztest runner
//! does), run by Go on the same input, and run on the Rust runtime.
//! Differences that are Go bugs, logged in port/DIVERGENCES.md, are
//! listed in [`expected_difference`].
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

fn go_super() -> Option<PathBuf> {
    std::env::var_os("SUPER").map(PathBuf::from)
}

/// Runs `super` with `args` and `input` on standard input.  Returns its
/// standard output or, if it fails, its standard error in `Err`.
fn run_go(sup: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(sup)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    let mut stdin = child.stdin.take().unwrap();
    let input = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(String::from_utf8(out.stdout).unwrap())
}

/// Go's DAG for `query` on standard input.
fn compile(sup: &Path, query: &str) -> Result<dag::Main, String> {
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-f",
        "bsup",
        query,
        "stdio:stdin",
    ];
    let out = Command::new(sup)
        .args(args)
        .output()
        .expect("running super");
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim_end().to_string());
    }
    Ok(dag::Main::from_bsup(&out.stdout).expect("reading DAG"))
}

/// Runs `main` on `input` and returns its output as SUP lines.
fn run(main: &dag::Main, input: &str) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.extend(f.format(&v).lines().map(String::from));
            }
        }
    }
    Ok(out)
}

/// Primitive values and small containers.
const ATOMS: &[&str] = &[
    // Strings with case variants of different UTF-8 lengths (the Kelvin
    // sign K, the long s ſ, dotted İ and dotless ı), sigmas, ß, and
    // combining characters.
    r#""foo""#,
    r#""FOO bar""#,
    r#""Foo""#,
    r#""xKy""#,
    r#""xky""#,
    r#""XKY""#,
    r#""ſ""#,
    r#""S""#,
    r#""mass""#,
    r#""maß""#,
    r#""İstanbul""#,
    r#""istanbul""#,
    r#""ıi""#,
    r#""ΣΑΣ""#,
    r#""σας""#,
    r#""é""#,
    r#""e\u0301""#,
    r#""ǅ""#,
    r#""ǆ""#,
    r#""\ufffd""#,
    r#""""#,
    // Strings with regexp and glob metacharacters.
    r#""a.b""#,
    r#""axb""#,
    r#""a*b""#,
    r#""aaab""#,
    r#""(x)""#,
    r#""[a]""#,
    r#""a\\b""#,
    r#""a=b""#,
    r#""x+y?""#,
    r#""^$""#,
    r#""a\nb""#,
    // Strings that look like other types.
    r#""1""#,
    r#""10""#,
    r#""1.5""#,
    r#""255""#,
    r#""10.0.0.1""#,
    r#""::1""#,
    r#""10.0.0.0/8""#,
    r#""1s""#,
    r#""2020-01-01T00:00:00Z""#,
    r#""true""#,
    r#""null""#,
    // Other primitive types.
    "1",
    "10",
    "-1",
    "255::uint8",
    "1::uint8",
    "1::int32",
    "1.",
    "1.5",
    "1.5::float32",
    "NaN",
    "true",
    "false",
    "null",
    "10.0.0.1",
    "10.1.2.3",
    "192.168.1.1",
    "::1",
    "fe80::1",
    "10.0.0.0/8",
    "10.0.0.0/16",
    "::/0",
    "1s",
    "1000000000ns",
    "2020-01-01T00:00:00Z",
    "2020-01-01T00:00:00.5Z",
    "0x666f6f",
    "0x01",
    "<string>",
    "<int64>",
    "00000000-0000-0000-0000-000000000001",
    // Named types, unions and enums.
    r#""foo"::mystr"#,
    "1::myint",
    r#""foo"::(int64|string)"#,
    "1::(int64|string)",
    r#""a.b"::(string|ip)"#,
    "10.0.0.1::(string|ip)",
    r#""foo"::enum(foo,bar)"#,
    r#""bar"::enum(foo,bar)"#,
    // Errors.
    r#"error("foo")"#,
    "error(1)",
    "error({a:\"xKy\"})",
];

/// The declarations of the named types of [`ATOMS`], which go before the
/// rows of an input.
const PRELUDE: &str = "type mystr=string\ntype myint=int64\n";

/// A deterministic pseudo-random sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A random value nested at most `depth` deep.
fn value(r: &mut Rng, depth: u32) -> String {
    if depth == 0 || r.below(3) == 0 {
        return ATOMS[r.below(ATOMS.len())].to_string();
    }
    let d = depth - 1;
    match r.below(11) {
        0 => format!("{{a:{}}}", value(r, d)),
        1 => format!("{{a:{},b:{}}}", value(r, d), value(r, d)),
        2 => format!("{{b:{}}}", value(r, d)),
        3 => format!("[{}]", value(r, d)),
        4 => format!("[{},{}]", value(r, d), value(r, d)),
        5 => format!("set[{},{}]", value(r, d), value(r, d)),
        6 => format!("map{{{}:{}}}", key(r, d), value(r, d)),
        7 => format!("error({})", value(r, d)),
        8 => format!("{{a:{},b?:{}}}", value(r, d), value(r, d)),
        9 => format!("{{a:{},b?:none::string}}", value(r, d)),
        // A union of a record and a string, holding either.
        _ => [
            format!("{{x:{}}}::({{x:string}}|string)", ATOMS[r.below(21)]),
            format!("{}::({{x:string}}|string)", ATOMS[r.below(21)]),
        ][r.below(2)]
        .clone(),
    }
}

/// A random value for a map key, which has no error in it, since Go
/// panics on a lookup in a map with error keys (port/DIVERGENCES.md,
/// "index and dot: a lookup in a map with error keys panics").
fn key(r: &mut Rng, depth: u32) -> String {
    loop {
        let k = value(r, depth);
        if !k.contains("error(") {
            return k;
        }
    }
}

/// Whether SUP reads `row`.  Some values don't parse (e.g., a map whose
/// entries have different types, or an IPv6 address as a map key), and
/// those rows are left out.
fn parses(row: &str) -> bool {
    let text = format!("{PRELUDE}{row}");
    let sctx = superdb::Context::new();
    let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
    matches!(r.read(), Ok(Some(_)))
}

/// `n` input rows `{a:...}` of random values (sometimes not records, or
/// with `a` an option).
fn rows(seed: u64, n: usize) -> Vec<String> {
    let mut r = Rng(seed);
    let mut out = Vec::new();
    while out.len() < n {
        let a = value(&mut r, 3);
        let row = match r.below(10) {
            0 => a,
            1 => format!("{{a?:{a}}}"),
            2 => format!("{{a?:none::string,b:{a}}}"),
            _ => format!("{{a:{a}}}"),
        };
        if parses(&row) {
            out.push(row);
        }
    }
    out
}

/// Search terms: keywords, quoted strings, globs, regexps, numbers, IPs,
/// nets, times, durations and Booleans.
const TERMS: &[&str] = &[
    "foo",
    "FOO",
    "k",
    "K",
    "xky",
    "s",
    "S",
    "ſ",
    "ß",
    "ss",
    "i",
    "İ",
    "ı",
    "σ",
    "Σ",
    "ς",
    "é",
    "ǅ",
    "bar",
    "'a.b'",
    "\"a*b\"",
    "'(x)'",
    "'[a]'",
    "'a\\\\b'",
    "'x+y?'",
    "'^$'",
    "a\\*b",
    "a\\=b",
    "'\\ufffd'",
    "''",
    "a*b",
    "a*",
    "*b",
    "*K*",
    "*é*",
    "/a.b/",
    "/(?i)k/",
    "/(?i)xky/",
    "/(?i)İ/",
    "/(?i)ſ/",
    "/^1$/",
    "/\\d+/",
    "/^$/",
    "/[[:upper:]]/",
    "/\\bbar\\b/",
    "/x\\+y/",
    "/(?s)a.b/",
    "1",
    "10",
    "-1",
    "255",
    "1.5",
    "1.",
    "0x01",
    "true",
    "10.0.0.1",
    "::1",
    "fe80::1",
    "10.0.0.0/8",
    "10.0.0.0/16",
    "192.168.0.0/16",
    "::/0",
    "1s",
    "2020-01-01T00:00:00Z",
    "00000000-0000-0000-0000-000000000001",
];

/// Regular expressions for `grep` and `~`, as SUP strings.
const PATTERNS: &[&str] = &[
    "foo",
    "(?i)foo",
    "k",
    "(?i)k",
    "(?i)xky",
    "(?i)K",
    "(?i)ſ",
    "(?i)s",
    "(?i)İ",
    "(?i)ı",
    "(?i)σ",
    "(?i)ǅ",
    "é",
    "a.b",
    "a\\\\.b",
    "^a",
    "b$",
    "^$",
    "",
    "\\\\d+",
    "[[:alpha:]]+\\\\.",
    "a\\\\*b",
    "\\\\(x\\\\)",
    "\\\\x{D800}",
    "\\\\x{FFFD}",
    "(?s)a.b",
    "a\\nb",
    "1",
    "10\\\\.0",
];

/// Patterns for `like`, as SUP strings.
const LIKES: &[&str] = &[
    "foo", "foo%", "%oo", "%o%", "f_o", "%", "_", "", "a.b", "a*b", "%K%", "x_y", "\\\\%", "%é",
    "a%b%",
];

/// The queries for one seed: a few of each kind.
fn queries(r: &mut Rng) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..6 {
        let t = TERMS[r.below(TERMS.len())];
        out.push(format!("search {t}"));
    }
    // Several terms, and a term searching one field.
    let (t1, t2) = (TERMS[r.below(TERMS.len())], TERMS[r.below(TERMS.len())]);
    // A regexp, an IPv6 net starting with a colon, or a negative number
    // can't follow another term without an operator.
    let t2 = if t2.starts_with(['/', ':', '-']) {
        "foo"
    } else {
        t2
    };
    out.push(format!("search {t1} or {t2}"));
    out.push(format!("search {t1} {t2}"));
    out.push(format!("search not {t1}"));
    // A search after a filter, whose output selects some of the values of
    // its input.
    let t3 = TERMS[r.below(TERMS.len())];
    out.push(format!("where grep(\"o\", this) | search {t3}"));
    out.push(format!("where not grep(\"(?i)k\", this) | search {t3}"));
    for _ in 0..3 {
        let p = PATTERNS[r.below(PATTERNS.len())];
        out.push(format!(
            "values {{g:grep(\"{p}\", this),ga:grep(\"{p}\", a),m:a ~ \"{p}\",t:this ~ \"{p}\"}}"
        ));
    }
    for _ in 0..2 {
        let p = LIKES[r.below(LIKES.len())];
        out.push(format!(
            "values {{l:a like \"{p}\",n:a not like \"{p}\",t:this like \"{p}\"}}"
        ));
    }
    out
}

/// Queries that every seed runs: match expressions and type assertions.
const FIXED_QUERIES: &[&str] = &[
    "values {s:a.(string),i:a.(int64),u:a.(int64|string),r:a.({x:string}),e:a.(error(string)),o:a.(option(string))}",
    "values match a when string upper(this) when int64 \"i\" when ip \"ip\" when error(string) \"e\" when {x:string} x",
    "values match a when int64|string 1 when [string] 2 when net 3 when option(string) 5 else 4",
    "values match this when {a:string} a when {b:string} b",
    "values match a with b:=this when string b when error(int64) error(this) else typeof(this)",
];

/// Go bugs that make Go's output differ from Rust's, which are logged in
/// port/DIVERGENCES.md: whether `got` (Rust) and `want` (Go) differ only
/// as one of them explains.
fn expected_difference(query: &str, want: &str, got: &str) -> bool {
    // Go's literal fast path searches for U+FFFD for a surrogate escape,
    // which matches nothing in Rust ("functions: wrong results (Go bug)",
    // grep and a literal with a surrogate escape).  (Go's optimizer makes
    // `~` of one a match of U+FFFD too, which Rust's doesn't, but these
    // queries run Go's DAG: "optimizer: a regexp match of a surrogate
    // escape becomes a match of U+FFFD".)
    query.contains("x{D800}") && want.replace(":true", ":false") == got.replace(":true", ":false")
}

/// Checks each of `queries` on `input` against Go.  Each Go failure
/// (e.g., a panic) is a difference to explain, as are differences in
/// the output.
fn check(sup: &Path, input: &[String], queries: &[String]) -> Vec<String> {
    let text = format!("{PRELUDE}{}", input.join("\n"));
    let mut failures = Vec::new();
    for query in queries {
        let main = match compile(sup, query) {
            Ok(m) => m,
            Err(e) => {
                failures.push(format!("Go fails to compile {query}: {e}"));
                continue;
            }
        };
        let got = match run(&main, &text) {
            Ok(got) => got,
            Err(e) => {
                failures.push(format!("{query}: Rust fails: {e}"));
                continue;
            }
        };
        let want = match run_go(sup, &["-s", "-c", query, "-"], &text) {
            Ok(out) => out.lines().map(String::from).collect::<Vec<_>>(),
            Err(e) => {
                failures.push(format!(
                    "{query}: Go fails ({})",
                    e.lines().next().unwrap_or("")
                ));
                continue;
            }
        };
        let filters = query.starts_with("search") || query.starts_with("where");
        if got.len() != want.len() && !filters {
            failures.push(format!("{query}: {} lines, want {}", got.len(), want.len()));
            continue;
        }
        if filters {
            // A search keeps rows, so its output doesn't line up with the
            // input: report the first difference.
            if got != want {
                let i = got
                    .iter()
                    .zip(&want)
                    .position(|(g, w)| g != w)
                    .unwrap_or(got.len().min(want.len()));
                failures.push(format!(
                    "{query}: {} rows, want {}; first difference at {i}:\nwant: {:?}\ngot:  {:?}",
                    got.len(),
                    want.len(),
                    want.get(i),
                    got.get(i)
                ));
            }
            continue;
        }
        // Each row gives a line, after any declarations of named types.
        let mut row = 0;
        for (g, w) in got.iter().zip(&want) {
            if g != w && !expected_difference(query, w, g) {
                failures.push(format!(
                    "{query}\nrow:  {}\nwant: {w}\ngot:  {g}",
                    input.get(row).map_or("?", |s| s.as_str())
                ));
            }
            if !w.starts_with("type ") {
                row += 1;
            }
        }
    }
    failures
}

fn check_seeds(seeds: std::ops::Range<u64>, n: usize) {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let threads: Vec<_> = seeds
        .map(|seed| {
            let sup = sup.clone();
            std::thread::spawn(move || {
                let mut r = Rng(seed * 7919 + 1);
                let mut qs = queries(&mut r);
                qs.extend(FIXED_QUERIES.iter().map(|q| q.to_string()));
                check(&sup, &rows(seed, n), &qs)
            })
        })
        .collect();
    let failures: Vec<String> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n\n")
    );
}

/// Random searches and matches over random nested values.
#[test]
fn random_searches() {
    check_seeds(1..13, 350);
}

/// Every search term on every atom, one atom per row, so every term
/// meets every type.
#[test]
fn every_term_on_every_atom() {
    let Some(sup) = go_super() else {
        eprintln!("SUPER not set; skipping");
        return;
    };
    let input: Vec<String> = ATOMS.iter().map(|a| format!("{{a:{a}}}")).collect();
    // A search is a filter, so each term's matches are compared as the
    // rows it keeps.
    let mut queries: Vec<String> = TERMS.iter().map(|t| format!("search {t}")).collect();
    queries.extend(
        PATTERNS
            .iter()
            .map(|p| format!("values {{g:grep(\"{p}\", this),m:a ~ \"{p}\"}}")),
    );
    queries.extend(LIKES.iter().map(|p| format!("values {{l:a like \"{p}\"}}")));
    queries.extend(FIXED_QUERIES.iter().map(|q| q.to_string()));
    let failures = check(&sup, &input, &queries);
    assert!(
        failures.is_empty(),
        "{} differences:\n\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n\n")
    );
}
