//! The Rust semantic pass and optimizer against Go's on every query in
//! super's test corpus (PORT.md's `--diff-dag`): the ztest and book
//! queries and the lines of `compiler/parser/valid.spq` and
//! `data/extra.spq`.
//!
//! For each query, `$SUPER compile -dag -dynamic -f bsup` (and with `-O`
//! for the optimized DAG) must agree with the Rust compiler: the same DAG,
//! compared as `superdb::Value`s through `superdb_dag::Marshal`, or the
//! same error message (which includes its position).  `-dynamic` keeps Go
//! from reading the files a query names to type them, so the comparison
//! doesn't depend on the working directory.  The Go bugs that Rust fixes
//! (see port/DIVERGENCES.md) are listed here as expected differences.
//!
//! It runs `$SUPER` on the queries in `$SUPER_SRC` (default
//! `~/repo/super-pin`).  Without `SUPER` it reports that it skipped and
//! passes.  `DAG_CORPUS_FILTER`, if set, keeps only the queries whose
//! text contains it, and `DAG_CORPUS_VERBOSE` prints every mismatch
//! before the assertion's (truncated) list.

#[allow(dead_code)] // `may_fail` isn't used here.
mod corpus;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use superdb::Value;
use superdb_compiler::{compiler, parser};

macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

#[derive(Clone, Debug)]
enum Outcome {
    /// Same DAG.
    SameDag,
    /// Both reject it with the same message.
    SameError,
    /// Go panics on a query port/DIVERGENCES.md lists; Rust rejects it.
    GoPanics(String),
    /// A difference listed in port/DIVERGENCES.md.
    Expected(&'static str),
    /// Rust rejects a query in [`NEEDS_RUNTIME_QUERIES`] because
    /// compile-time evaluation needs the runtime, which isn't ported yet
    /// (the semantic pass's local interpreter is minimal), and its other
    /// errors are Go's.  These are reported but don't fail the test.
    NeedsRuntime(String),
    /// Anything else, with its category and details.
    Mismatch(String, String),
}

#[test]
fn dag_matches_go() {
    run(false);
}

#[test]
#[ignore = "the optimizer isn't ported yet"]
fn optimized_dag_matches_go() {
    run(true);
}

fn run(optimize: bool) {
    let name = if optimize {
        "optimized_dag_matches_go"
    } else {
        "dag_matches_go"
    };
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED dag_corpus::{name}: SUPER is not set");
        return;
    };
    let src = std::env::var_os("SUPER_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join("repo/super-pin"));
    assert!(
        src.join("compiler/parser").is_dir(),
        "SUPER_SRC: {} is not a super source tree",
        src.display()
    );
    let mut queries = corpus::ztest_queries(&src);
    queries.extend(corpus::book_queries(&src));
    queries.extend(corpus::line_queries(
        &src.join("compiler/parser/valid.spq"),
        "compiler/parser/valid.spq",
    ));
    queries.extend(corpus::line_queries(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/extra.spq"),
        "superdb-compiler/tests/data/extra.spq",
    ));
    queries.extend(corpus::line_queries(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/dag_edges.spq"),
        "superdb-compiler/tests/data/dag_edges.spq",
    ));
    if let Ok(filter) = std::env::var("DAG_CORPUS_FILTER") {
        queries.retain(|q| q.text.contains(&filter) || q.source.contains(&filter));
    }
    // A query starting with '-' would be read as a flag.
    queries.retain(|q| !q.text.starts_with('-'));
    let texts: Vec<&str> = queries.iter().map(|q| q.text.as_str()).collect();
    let sources: Vec<&str> = queries.iter().map(|q| q.source.as_str()).collect();
    check(&sup, &texts, &sources, name, optimize);
}

/// Compares the Rust compiler with Go's on each of `texts` and fails if any
/// differ.
fn check(sup: &std::ffi::OsStr, texts: &[&str], sources: &[&str], name: &str, optimize: bool) {
    let results = Mutex::new(vec![None; texts.len()]);
    let next = Mutex::new(0);
    let nthreads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    std::thread::scope(|s| {
        let sources = &sources;
        for _ in 0..nthreads {
            std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn_scoped(s, || {
                    loop {
                        let i = {
                            let mut next = next.lock().unwrap();
                            *next += 1;
                            *next - 1
                        };
                        let Some(q) = texts.get(i) else { break };
                        let r = compare(sup, q, sources[i], optimize);
                        results.lock().unwrap()[i] = Some(r);
                    }
                })
                .unwrap();
        }
    });
    let results: Vec<Outcome> = results
        .into_inner()
        .unwrap()
        .into_iter()
        .flatten()
        .collect();

    let count = |pred: &dyn Fn(&Outcome) -> bool| results.iter().filter(|r| pred(r)).count();
    let same_dag = count(&|r| matches!(r, Outcome::SameDag));
    let same_err = count(&|r| matches!(r, Outcome::SameError));
    let panics = count(&|r| matches!(r, Outcome::GoPanics(_)));
    let expected = count(&|r| matches!(r, Outcome::Expected(_)));
    let needs_runtime = count(&|r| matches!(r, Outcome::NeedsRuntime(_)));
    let mut mismatches = Vec::new();
    let mut by_category = BTreeMap::<&str, usize>::new();
    let verbose = std::env::var_os("DAG_CORPUS_VERBOSE").is_some();
    for ((text, source), r) in texts.iter().zip(sources).zip(&results) {
        match r {
            Outcome::GoPanics(why) => report!("  go panics {source}: {why}"),
            Outcome::Expected(why) => report!("  expected difference {source}: {why}"),
            Outcome::NeedsRuntime(why) => report!("  needs runtime {source}: {why}"),
            Outcome::Mismatch(cat, why) => {
                *by_category.entry(cat).or_default() += 1;
                let m = format!("{source} [{cat}]: {why}\n  query: {text:?}");
                if verbose {
                    report!("{m}");
                }
                mismatches.push(m);
            }
            _ => {}
        }
    }
    let mut cats: Vec<_> = by_category.into_iter().collect();
    cats.sort_by_key(|c| std::cmp::Reverse(c.1));
    report!(
        "{name}: {} queries: {} same DAG, {} same error, {} Go panics \
         (Rust rejects), {} expected differences, {} need the runtime, \
         {} mismatches {:?}",
        texts.len(),
        same_dag,
        same_err,
        panics,
        expected,
        needs_runtime,
        mismatches.len(),
        cats
    );
    assert!(same_dag > 0, "no query matched");
    const SHOW: usize = 50;
    assert!(
        mismatches.is_empty(),
        "{} of {} queries mismatched (first {SHOW}):\n{}",
        mismatches.len(),
        texts.len(),
        mismatches
            .iter()
            .take(SHOW)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn compare(sup: &std::ffi::OsStr, query: &str, source: &str, optimize: bool) -> Outcome {
    let mut cmd = Command::new(sup);
    cmd.args(["compile", "-dag", "-dynamic", "-f", "bsup"]);
    if optimize {
        cmd.arg("-O");
    }
    // Run where no file a query names exists.
    let out = cmd
        .arg(query)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("running $SUPER");
    let rust = std::panic::catch_unwind(|| rust_dag(query, optimize))
        .unwrap_or_else(|e| Err(RustErr::Panic(panic_message(&e))));
    if let Err(RustErr::Panic(msg)) = &rust {
        return Outcome::Mismatch("Rust panics".into(), msg.clone());
    }
    if let Err(RustErr::Compile(msg)) = &rust
        && let Some(line) = msg.lines().find(|l| is_unported(l))
    {
        return needs_runtime(query, source, msg, line, &out);
    }
    if !out.status.success() {
        let go_err = String::from_utf8_lossy(&out.stderr).into_owned();
        return match rust {
            Ok(_) if go_err.starts_with("panic:") => match expected(query) {
                Some(why) => Outcome::Expected(why),
                None => Outcome::Mismatch(
                    "Go panics, Rust accepts".into(),
                    go_err.lines().next().unwrap().to_string(),
                ),
            },
            Ok(_) => Outcome::Mismatch("Go rejects, Rust accepts".into(), go_err),
            Err(_) if go_err.starts_with("panic:") => match expected(query) {
                Some(_) => Outcome::GoPanics(go_err.lines().next().unwrap().to_string()),
                None => Outcome::Mismatch(
                    "Go panics on a query DIVERGENCES.md doesn't list".into(),
                    go_err.lines().next().unwrap().to_string(),
                ),
            },
            Err(e) => {
                let rust_err = format!("{e}\n");
                if rust_err == go_err {
                    Outcome::SameError
                } else if let Some(why) = expected_error_difference(query, &go_err, &rust_err) {
                    Outcome::Expected(why)
                } else {
                    Outcome::Mismatch(
                        format!("different errors: {}", error_category(&rust_err)),
                        format!("\n  go:   {go_err:?}\n  rust: {rust_err:?}"),
                    )
                }
            }
        };
    }
    let go_val = match superdb::bsup::Reader::new(&out.stdout[..]).next_value() {
        Ok(Some(v)) => v,
        _ => return Outcome::Mismatch("harness".into(), "reading Go's BSUP".into()),
    };
    let rust_val = match rust {
        Ok(v) => v,
        Err(e) => {
            if let Some(why) = expected(query) {
                return Outcome::Expected(why);
            }
            let e = e.to_string();
            return Outcome::Mismatch(
                format!("Go accepts, Rust rejects: {}", error_category(&e)),
                e,
            );
        }
    };
    if rust_val == go_val {
        return Outcome::SameDag;
    }
    if let Some(name) = subquery_name(query) {
        return one_line_names(&go_val, &rust_val, name);
    }
    let (path, g, r) = first_difference(&go_val, &rust_val, String::new());
    if let Some(why) = expected_dag_difference(query, &path, &g, &r) {
        return Outcome::Expected(why);
    }
    Outcome::Mismatch(
        format!("different DAGs at {}", path_category(&path)),
        format!("at {path}:\n  go:   {g}\n  rust: {r}"),
    )
}

/// The tails of the semantic pass's errors for what isn't ported yet: an
/// expression its local interpreter can't evaluate at compile time.
const UNPORTED: &[&str] = &["requires the runtime (not yet ported)"];

fn is_unported(line: &str) -> bool {
    UNPORTED.iter().any(|u| line.contains(u))
}

/// The queries, by source, that Rust rejects because compile-time
/// evaluation needs the runtime (see port/DIVERGENCES.md).  Pinned so a change that sends another query here
/// fails the test.
const NEEDS_RUNTIME_QUERIES: &[&str] = &[
    "compiler/semantic/ztests/const-join.yaml#0",
    "compiler/semantic/ztests/const-subquery-backward.yaml#0",
    "compiler/semantic/ztests/const-subquery.yaml#0",
    "compiler/semantic/ztests/const-to-func.yaml#0",
    "compiler/ztests/const-named-type.yaml#0",
    "compiler/ztests/let.yaml#6",
    "compiler/ztests/let.yaml#7",
    "runtime/ztests/expr/const-option.yaml#0",
    "runtime/ztests/expr/dot-map.yaml#2",
    "runtime/ztests/expr/function/now.yaml#0",
    "runtime/ztests/expr/function/upcast.yaml#5",
    "runtime/ztests/expr/in.yaml#3",
    "runtime/ztests/expr/shape-map.yaml#0",
    "runtime/ztests/expr/type-map.yaml#0",
    "book/src/super-sql/declarations/constants.md:40",
    "book/src/super-sql/types/map.md:67",
    "superdb-compiler/tests/data/dag_edges.spq:26",
    "superdb-compiler/tests/data/dag_edges.spq:27",
    "superdb-compiler/tests/data/dag_edges.spq:28",
    "superdb-compiler/tests/data/dag_edges.spq:37",
    "superdb-compiler/tests/data/dag_edges.spq:38",
    "superdb-compiler/tests/data/dag_edges.spq:39",
    "superdb-compiler/tests/data/dag_edges.spq:40",
    "superdb-compiler/tests/data/dag_edges.spq:41",
    "superdb-compiler/tests/data/dag_edges.spq:42",
    "superdb-compiler/tests/data/dag_edges.spq:43",
    "superdb-compiler/tests/data/dag_edges.spq:44",
    "superdb-compiler/tests/data/dag_edges.spq:45",
    "superdb-compiler/tests/data/dag_edges.spq:46",
    "superdb-compiler/tests/data/dag_edges.spq:47",
    "superdb-compiler/tests/data/dag_edges.spq:48",
    "superdb-compiler/tests/data/dag_edges.spq:49",
    "superdb-compiler/tests/data/dag_edges.spq:50",
    "superdb-compiler/tests/data/dag_edges.spq:51",
    "superdb-compiler/tests/data/dag_edges.spq:52",
    "superdb-compiler/tests/data/dag_edges.spq:53",
    "superdb-compiler/tests/data/dag_edges.spq:54",
    "superdb-compiler/tests/data/dag_edges.spq:55",
];

/// The outcome for a query on which Rust reports `msg`, whose line `line`
/// says it needs the runtime: the query must be pinned, and Rust's other
/// errors must be among Go's, if Go rejects it.
fn needs_runtime(
    query: &str,
    source: &str,
    msg: &str,
    line: &str,
    go: &std::process::Output,
) -> Outcome {
    if !NEEDS_RUNTIME_QUERIES.contains(&source) {
        return Outcome::Mismatch(
            "needs the runtime but isn't in NEEDS_RUNTIME_QUERIES".into(),
            format!("{source}: {line}"),
        );
    }
    if !go.status.success() {
        let go_err = String::from_utf8_lossy(&go.stderr).into_owned();
        if go_err.starts_with("panic:") {
            if expected(query).is_none() {
                return Outcome::Mismatch(
                    "Go panics on a query DIVERGENCES.md doesn't list".into(),
                    go_err.lines().next().unwrap().to_string(),
                );
            }
        } else {
            let go_errs = error_blocks(&go_err);
            let extra: Vec<_> = error_blocks(msg)
                .into_iter()
                .filter(|b| !is_unported(b) && !go_errs.contains(b))
                .collect();
            if !extra.is_empty() {
                return Outcome::Mismatch(
                    "needs the runtime, with errors Go doesn't report".into(),
                    format!("\n  go:   {go_err:?}\n  rust: {msg:?}"),
                );
            }
        }
    }
    Outcome::NeedsRuntime(line.to_string())
}

/// Splits an error message into its errors: a line with a position
/// (" at line N, column M:") and the two lines that show it, or a line
/// alone.
fn error_blocks(msg: &str) -> Vec<String> {
    let lines: Vec<&str> = msg.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let n = if lines[i].contains(" at line ") && lines[i].ends_with(':') {
            3
        } else {
            1
        };
        let end = (i + n).min(lines.len());
        blocks.push(lines[i..end].join("\n"));
        i = end;
    }
    blocks
}

enum RustErr {
    Compile(String),
    Panic(String),
}

impl std::fmt::Display for RustErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RustErr::Compile(s) | RustErr::Panic(s) => f.write_str(s),
        }
    }
}

fn rust_dag(query: &str, optimize: bool) -> Result<Value, RustErr> {
    let ast = parser::parse_text(query).map_err(|e| RustErr::Compile(e.to_string()))?;
    let env = compiler::Environment {
        dynamic: true,
        ..Default::default()
    };
    let mut main =
        compiler::analyze(&ast, &env, false).map_err(|e| RustErr::Compile(e.to_string()))?;
    if optimize {
        compiler::optimize(&mut main, &env, 0).map_err(|e| RustErr::Compile(e.to_string()))?;
    }
    main.to_value()
        .map_err(|e| RustErr::Compile(format!("marshaling the DAG: {e}")))
}

fn panic_message(e: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = e.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = e.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".into()
    }
}

/// The first line of an error, without its position, to group mismatches.
fn error_category(err: &str) -> String {
    let line = err.lines().next().unwrap_or("");
    let line = line.split(" at line ").next().unwrap_or(line);
    line.chars().take(60).collect()
}

/// The path of a difference without array indexes, to group mismatches.
fn path_category(path: &str) -> String {
    let mut s = String::new();
    let mut in_index = false;
    for c in path.chars() {
        match c {
            '[' => {
                in_index = true;
                s.push_str("[]");
            }
            ']' => in_index = false,
            _ if !in_index => s.push(c),
            _ => {}
        }
    }
    s
}

/// The queries whose results differ from Go's because of the Go bugs that
/// port/DIVERGENCES.md lists (by its section titles).  The queries are in
/// data/dag_edges.spq.
const EXPECTED: &[(&str, &str)] = &[
    (
        "values {(values 1 | skip 1)}",
        "semantic: formatting some operators in a subquery's column name panics",
    ),
    (
        "values {(values 1 | assert this==1)}",
        "semantic: formatting some operators in a subquery's column name panics",
    ),
    (
        "values {(values 1 | shapes)}",
        "semantic: formatting some operators in a subquery's column name panics",
    ),
    (
        "values {(values 1 | infer)}",
        "semantic: formatting some operators in a subquery's column name panics",
    ),
    (
        "values {(values 1 | count)}",
        "semantic: formatting some operators in a subquery's column name panics",
    ),
    (
        "values {(values 1 | cross join (values 2))}",
        "semantic: formatting some operators in a subquery's column name panics",
    ),
    (
        "values {(from :branches)}",
        "semantic: formatting some operators in a subquery's column name panics",
    ),
    ("values -0.0", "SUP formats -0.0 as `0.`"),
    (
        "fn f(x,x): 1 values 1",
        "semantic: duplicate function parameters panic",
    ),
    (
        "fn f(g,g): g(1) values f(&upper,&lower)",
        "semantic: duplicate function parameters panic",
    ),
    (
        "values map([1], lambda x,x: x)",
        "semantic: duplicate function parameters panic",
    ),
    ("drop this", "semantic: `drop this` panics"),
    (
        "select a from (values {a:1}) group by 99999999999999999999",
        "semantic: an out-of-range ordinal panics",
    ),
    (
        "select a from (values {a:1}) order by 99999999999999999999",
        "semantic: an out-of-range ordinal panics",
    ),
    (
        "values (&upper)",
        "semantic: a function reference used as a value panics",
    ),
    (
        "fn f(g): g values f(&upper)",
        "semantic: a function reference used as a value panics",
    ),
    (
        "fn f(g): [g] values f(&upper)",
        "semantic: a function reference used as a value panics",
    ),
    (
        "select (values 1 | put x:=1) as y from (values {a:1})",
        "semantic: an assignment in a SQL expression's pipe subquery panics",
    ),
    (
        "select (values 1 | cut x:=1) as y from (values {a:1})",
        "semantic: an assignment in a SQL expression's pipe subquery panics",
    ),
    (
        "select (values {a:1} | rename b:=a) as y from (values {a:1})",
        "semantic: an assignment in a SQL expression's pipe subquery panics",
    ),
    (
        "select (values 1 | count() by k:=this) as y from (values {a:1})",
        "semantic: an assignment in a SQL expression's pipe subquery panics",
    ),
    (
        "select * from (values {a:1}) where exists (values 1 | put x:=1)",
        "semantic: an assignment in a SQL expression's pipe subquery panics",
    ),
    (
        "select * from (values {a:1}) order by (values 1 | put x:=1)",
        "semantic: an assignment in a SQL expression's pipe subquery panics",
    ),
    (
        "select [values 1 | put x:=1] as y from (values {a:1})",
        "semantic: an assignment in a SQL expression's pipe subquery panics",
    ),
    (
        "fn f(x,x): x values f(1,2)",
        "semantic: duplicate function parameters panic",
    ),
    (
        "values (lambda x,x: x)(1,2)",
        "semantic: duplicate function parameters panic",
    ),
    (
        "select * from (values 1) order by 1",
        "semantic: an ORDER BY ordinal over a dynamic select panics",
    ),
    (
        "select t.* from (values {a:1,b:2}) order by 1",
        "semantic: an ORDER BY ordinal over a dynamic select panics",
    ),
    (
        "const x = (values 1 | pass) values x",
        "semantic: compile-time evaluation of `pass` or `count` panics",
    ),
    (
        "head (values 1 | pass)",
        "semantic: compile-time evaluation of `pass` or `count` panics",
    ),
    (
        "select (values 1 | count) as x from (values {a:1}) group by (values 1 | count)",
        "semantic: comparing expressions panics on some operators",
    ),
    (
        "select (values 1 | pass) as x from (values {a:1}) group by (values 1 | pass)",
        "semantic: comparing expressions panics on some operators",
    ),
    (
        "select map{1:2,3:4} as x from (values {a:1}) group by map{1:2}",
        "semantic: comparing map expressions ignores their lengths",
    ),
    (
        "select map{1:2} as x from (values {a:1}) group by map{1:2,3:4}",
        "semantic: comparing map expressions ignores their lengths",
    ),
];

/// The queries with a column name derived from a subquery, which Rust
/// writes on one line where Go writes it on several (port/DIVERGENCES.md,
/// "column names derived from subqueries are on one line"), and that name.
const SUBQUERY_NAMES: &[(&str, &str)] = &[
    ("select (select 1)", "(select 1)"),
    ("select exists (select 1)", "exists (select 1)"),
    ("values {(values 1)}", "(values 1)"),
    ("select [values 1]", "[values 1]"),
    ("select 1 in (select 1)", "1 in (select 1)"),
    ("values {(values 1 | put x:=1)}", "(values 1 | put x:=1)"),
    (
        "select (select t.a, count(*) as c from (values {a:1}) as t join (values {a:1}) as u on t.a=u.a where t.a>0 group by t.a having count(*)>0 order by t.a limit 1)",
        "(select t.a, count() as c from (values {a:1}) as t inner join (values {a:1}) as u on t.a=u.a where t.a>0 group by t.a having count()>0 order by t.a limit 1)",
    ),
    (
        "select (select (select (select 1)))",
        "(select (select (select 1)))",
    ),
    (
        "values {(values 1 | fork (pass) (pass) | sort this | aggregate count() by k:=this | head 1)}",
        "(values 1 | fork (pass) (pass) | sort this | aggregate count() by k:=this | head 1)",
    ),
    (
        "values {(unnest [1,2] | switch this case 1 (pass) default (pass) | where this>0 | count())}",
        "(unnest [1,2] | switch this case 1 (pass) default (pass) | where this>0 | aggregate count())",
    ),
    (
        "values {(fn f(x): (x+1) values f(1))}",
        "((fn f(x): (x+1) values f(1)))",
    ),
    (
        "values {[unnest [1] into (values this)]}",
        "[unnest [1] into (values this)]",
    ),
    (
        "select (with c as (select 1) select * from c union all select 2)",
        "(with c as (select 1) select * from c union all select 2)",
    ),
];

fn subquery_name(query: &str) -> Option<&'static str> {
    SUBQUERY_NAMES
        .iter()
        .find(|(q, _)| *q == query)
        .map(|(_, name)| *name)
}

/// The outcome for a query in [`SUBQUERY_NAMES`]: Rust's DAG must be Go's
/// with its multi-line strings on one line, and hold `name`.
fn one_line_names(go: &Value, rust: &Value, name: &str) -> Outcome {
    let go = collapse_strings(go);
    if &go != rust {
        let (path, g, r) = first_difference(&go, rust, String::new());
        return Outcome::Mismatch(
            "different DAGs, after putting Go's subquery names on one line".into(),
            format!("at {path}:\n  go:   {g}\n  rust: {r}"),
        );
    }
    if !holds_string(rust, name) {
        return Outcome::Mismatch(
            "a pinned subquery name isn't in the DAG".into(),
            format!("{name:?}"),
        );
    }
    Outcome::Expected("column names derived from subqueries are on one line")
}

/// `v` with each string Go's formatter wrote on several lines on one.
fn collapse_strings(v: &Value) -> Value {
    match v {
        Value::String(s) if s.contains('\n') => Value::String(one_line(s)),
        Value::Record(fields) => Value::Record(
            fields
                .iter()
                .map(|(n, x)| (n.clone(), collapse_strings(x)))
                .collect(),
        ),
        Value::Array(t, xs) => Value::Array(t.clone(), xs.iter().map(collapse_strings).collect()),
        Value::Union(t, x) => Value::Union(t.clone(), Box::new(collapse_strings(x))),
        _ => v.clone(),
    }
}

/// Go's multi-line formatting of `s` on one line: a run of spaces that
/// holds a newline or is an indent (two or more) is a single space, or
/// nothing after an opening bracket or before a closing one; and Go's
/// `exists(` is spaced as it's typed.
fn one_line(s: &str) -> String {
    let s = s.replace("exists(", "exists (");
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ' ' || chars[i] == '\n' {
            let start = i;
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\n') {
                i += 1;
            }
            let run = &chars[start..i];
            if run.len() == 1 && run[0] == ' ' {
                out.push(' ');
                continue;
            }
            let after_open = matches!(out.chars().last(), None | Some('(' | '['));
            let before_close = matches!(chars.get(i), None | Some(')' | ']'));
            if !after_open && !before_close {
                out.push(' ');
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn holds_string(v: &Value, s: &str) -> bool {
    match v {
        Value::String(x) => x == s,
        Value::Record(fields) => fields.iter().any(|(_, x)| holds_string(x, s)),
        Value::Array(_, xs) => xs.iter().any(|x| holds_string(x, s)),
        Value::Union(_, x) => holds_string(x, s),
        _ => false,
    }
}

fn expected(query: &str) -> Option<&'static str> {
    EXPECTED
        .iter()
        .find(|(q, _)| *q == query)
        .map(|(_, why)| *why)
}

/// The differences from Go's DAGs that port/DIVERGENCES.md lists.
fn expected_dag_difference(
    query: &str,
    _path: &str,
    _go: &str,
    _rust: &str,
) -> Option<&'static str> {
    expected(query)
}

/// The differences from Go's errors that port/DIVERGENCES.md lists.
fn expected_error_difference(query: &str, _go: &str, _rust: &str) -> Option<&'static str> {
    expected(query)
}

/// Returns the path to the first place where `a` and `b` differ and the
/// values there.
fn first_difference(a: &Value, b: &Value, path: String) -> (String, String, String) {
    match (a, b) {
        (Value::Record(fa), Value::Record(fb))
            if fa.len() == fb.len() && fa.iter().zip(fb).all(|(x, y)| x.0 == y.0) =>
        {
            for ((name, x), (_, y)) in fa.iter().zip(fb) {
                if x != y {
                    return first_difference(x, y, format!("{path}.{name}"));
                }
            }
        }
        (Value::Record(fa), Value::Record(fb)) => {
            if let (Some(Value::String(ka)), Some(Value::String(kb))) = (
                fa.iter().find(|f| f.0 == "kind").map(|f| &f.1),
                fb.iter().find(|f| f.0 == "kind").map(|f| &f.1),
            ) && ka != kb
            {
                return (format!("{path}.kind"), ka.clone(), kb.clone());
            }
        }
        (Value::Array(_, xa), Value::Array(_, xb)) if xa.len() == xb.len() => {
            for (i, (x, y)) in xa.iter().zip(xb).enumerate() {
                if x != y {
                    return first_difference(x, y, format!("{path}[{i}]"));
                }
            }
        }
        (Value::Array(_, xa), Value::Array(_, xb)) => {
            for (i, (x, y)) in xa.iter().zip(xb).enumerate() {
                if x != y {
                    return first_difference(x, y, format!("{path}[{i}]"));
                }
            }
            return (
                format!("{path}.len"),
                xa.len().to_string(),
                xb.len().to_string(),
            );
        }
        (Value::Union(_, x), Value::Union(_, y)) if x != y => {
            return first_difference(x, y, path);
        }
        _ => {}
    }
    (path, a.to_string(), b.to_string())
}
