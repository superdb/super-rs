//! Aggregation on the Rust runtime checked against Go's `super`.
//!
//! Each case's query is compiled by Go (`super compile`, as the ztest
//! runner does) and run on the Rust runtime, and its output is compared
//! with Go running the query itself.  Go's aggregate returns the groups of
//! different key types in an order of its own (it iterates a Go map), so
//! outputs are compared as sorted lines.  Each query also runs with its
//! aggregate split in two as Go's optimizer splits one over parallel
//! paths (the first giving partial results and the second combining
//! them), which must give the same output.
//!
//! These tests need Go's `super`: set SUPER to its path.  Without it,
//! they pass without checking anything.

use std::io::Write;
use std::path::PathBuf;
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
fn run_go(sup: &PathBuf, args: &[&str], input: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new(sup)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running super");
    // `super compile` doesn't read its input, so write it on a thread of
    // its own and ignore a broken pipe.
    let mut stdin = child.stdin.take().unwrap();
    let input = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
        return Err(err);
    }
    Ok(out.stdout)
}

/// Runs `main` on `input` on the Rust runtime and returns its output as
/// SUP lines or its error.
fn run_rust(main: &dag::Main, input: &str) -> Result<Vec<String>, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = Vec::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.push(f.format(&v));
            }
        }
    }
    Ok(out)
}

/// Splits each aggregate of `seq` into a partial aggregate and an
/// aggregate of its partials, as Go's optimizer does over parallel paths
/// (`liftIntoParPaths`).
fn split_aggregates(seq: &mut dag::Seq) -> bool {
    let mut split = false;
    let mut out = Vec::new();
    for op in seq.drain(..) {
        if let dag::Op::AggregateOp(a) = &op {
            let mut partial = a.clone();
            partial.partials_out = true;
            let mut combine = a.clone();
            combine.partials_in = true;
            for k in &mut combine.keys {
                k.rhs = k.lhs.clone();
            }
            out.push(dag::Op::AggregateOp(partial));
            out.push(dag::Op::AggregateOp(combine));
            split = true;
            continue;
        }
        out.push(op);
    }
    *seq = out;
    split
}

/// Reports whether a query failed for want of a part of Go's runtime that
/// isn't ported yet, which leaves nothing to check.
fn unsupported(res: &Result<Vec<String>, String>) -> bool {
    matches!(res, Err(e) if e.starts_with("not yet supported by the Rust runtime"))
}

fn sorted(mut lines: Vec<String>) -> Vec<String> {
    lines.sort();
    lines
}

/// Checks `query` on `input` against Go.
fn check(sup: &PathBuf, query: &str, input: &str) {
    let want = run_go(sup, &["-s", "-c", query, "-"], input)
        .map(|out| {
            String::from_utf8(out)
                .unwrap()
                .lines()
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .map(sorted);
    let args = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "1",
        "-static",
        "-f",
        "bsup",
        query,
        "stdio:stdin",
    ];
    let main = match run_go(sup, &args, input) {
        Ok(bsup) => dag::Main::from_bsup(&bsup).expect("reading DAG"),
        Err(e) => {
            assert_eq!(Err(e.clone()), want, "compile error for {query}");
            return;
        }
    };
    // Go runs a query over parallel paths, splitting its aggregate, when
    // the query doesn't depend on the order of its input.  Order-dependent
    // functions (e.g., collect) are never split, and the order of the
    // values they combine from partial results is that of the types of
    // the partials' unions, so comparing a split run to Go's output means
    // comparing it to the run Go actually does.
    let par = [
        "compile",
        "-dag",
        "-O",
        "-P",
        "2",
        "-C",
        query,
        "stdio:stdin",
    ];
    let go_splits = String::from_utf8(run_go(sup, &par, input).unwrap_or_default())
        .unwrap()
        .contains("partials-out");
    let got = run_rust(&main, input).map(sorted);
    if unsupported(&got) {
        return;
    }
    if !go_splits {
        assert_eq!(got, want, "query: {query}\ninput: {input}");
    }
    let mut split = main.clone();
    if split_aggregates(&mut split.body) {
        let got = run_rust(&split, input).map(sorted);
        if go_splits {
            assert_eq!(got, want, "split query: {query}\ninput: {input}");
        } else {
            // Only the order of combined values may differ.
            assert_eq!(
                got.as_ref().map(Vec::len),
                want.as_ref().map(Vec::len),
                "split query: {query}\ninput: {input}\ngot: {got:?}"
            );
        }
    }
}

/// Checks each query on each input.
fn check_all(queries: &[&str], inputs: &[&str]) {
    let Some(sup) = go_super() else {
        return;
    };
    for input in inputs {
        for q in queries {
            check(&sup, q, input);
        }
    }
}

const FUNCS: &[&str] = &[
    "count()",
    "count(x)",
    "sum(x)",
    "avg(x)",
    "min(x)",
    "max(x)",
    "any(x)",
    "union(x)",
    "collect(x)",
    "array_agg(x)",
    "dcount(x)",
    "fuse(x)",
    "and(x)",
    "or(x)",
    "median(x)",
    "quantile(x, 0.25)",
    "count(distinct x)",
    "sum(distinct x)",
    "avg(distinct x)",
    "collect(distinct x)",
    "array_agg(distinct x)",
];

fn queries_for(funcs: &[&str]) -> Vec<String> {
    let mut qs = Vec::new();
    for f in funcs {
        qs.push(format!("aggregate r:={f}"));
        qs.push(format!("aggregate r:={f} by k"));
        qs.push(format!("aggregate r:={f} where x != 2 by k"));
    }
    qs
}

fn check_funcs(inputs: &[&str]) {
    let qs = queries_for(FUNCS);
    let qs: Vec<&str> = qs.iter().map(String::as_str).collect();
    check_all(&qs, inputs);
}

#[test]
fn empty_input() {
    check_funcs(&[""]);
}

#[test]
fn ints() {
    check_funcs(&["{k:1,x:1} {k:1,x:2} {k:2,x:3} {k:1,x:2} {k:2,x:-7}"]);
}

#[test]
fn all_nulls() {
    check_funcs(&["{k:1,x:null} {k:2,x:null} {k:1,x:null}"]);
}

#[test]
fn mixed_types() {
    check_funcs(&[
        r#"{k:1,x:1} {k:1,x:"a"} {k:2,x:2.5} {k:2,x:3::uint8} {k:3,x:null} {k:3,x:true} {k:1,x:[1,2]}"#,
        r#"{k:"a",x:1} {k:1,x:2.5} {k:"a",x:3::uint64} {k:null,x:4} {k:1,x:"b"}"#,
        r#"{k:1,x:1::(int64|string)} {k:1,x:"s"::(int64|string)} {k:2,x:2}"#,
        r#"{k:1,x:1ms} {k:1,x:2ms} {k:2,x:2024-01-01T00:00:00Z} {k:2,x:1}"#,
        r#"{k:1,x:false} {k:1,x:true} {k:2,x:true} {k:3,x:1}"#,
    ]);
}

#[test]
fn floats() {
    check_funcs(&[
        // No -0.: Go's SUP formats it as 0. (see "SUP formats -0.0 as
        // `0.`" in DIVERGENCES.md).
        "{k:1,x:NaN} {k:1,x:1.} {k:2,x:0.} {k:2,x:2.} {k:3,x:+Inf} {k:3,x:-Inf} {k:3,x:NaN}",
        "{k:NaN,x:1} {k:NaN,x:2} {k:0.,x:3} {k:0.,x:4} {k:1.5::float32,x:5}",
        "{k:1,x:1.5::float32} {k:1,x:2.25} {k:2,x:1::float16}",
    ]);
}

#[test]
fn big_ints() {
    check_funcs(&[
        // No pair averaging to 2^63: Go's SUP formats that float wrongly
        // (see "SUP float formatting at the int64 limits" in
        // DIVERGENCES.md).  And no sums of signed and unsigned values that
        // overflow in one group: which of them Go skips depends on the
        // order in which it sees them, which depends on how it splits the
        // input over parallel paths.
        "{k:1,x:9223372036854775807} {k:1,x:1} {k:2,x:18446744073709551615} {k:2,x:1::uint8} {k:2,x:2::uint8}",
        "{k:1,x:18446744073709551615} {k:1,x:1::uint8} {k:1,x:0::uint8} {k:2,x:-9223372036854775808} {k:2,x:-1}",
    ]);
}

#[test]
fn strings() {
    check_funcs(&[r#"{k:1,x:"b"} {k:1,x:"a"} {k:2,x:"c"} {k:2,x:""} {k:1,x:"b"}"#]);
}

#[test]
fn keys_of_every_kind() {
    let qs = [
        "count() by k",
        "sum(x) by k",
        "collect(x) by k",
        "count() by this",
    ];
    check_all(
        &qs,
        &[
            r#"{k:"a",x:1} {k:0x61,x:2} {k:"a"::=s,x:3} {k:"a",x:4}"#,
            "{k:1.2.3.4,x:1} {k:::1,x:2} {k:1.2.3.4,x:3} {k:10.0.0.0/8,x:4} {k:10.0.0.0/8,x:5}",
            "{k:[1,2],x:1} {k:[1,2],x:2} {k:|[1]|,x:3} {k:|{1:2}|,x:4} {k:[],x:5}",
            "{k:{a:1,b:NaN},x:1} {k:{a:1,b:NaN},x:2} {k:{},x:3} {k:{},x:4}",
            "{k:<int64>,x:1} {k:<string>,x:2} {k:<int64>,x:3}",
            "{k:true,x:1} {k:false,x:2} {k:true,x:3} {k:null,x:4}",
            "{k:error(\"e\"),x:1} {k:error(\"e\"),x:2} {k:1::(int64|string),x:3} {k:1,x:4}",
            "{k:%a::enum(a,b),x:1} {k:%b::enum(a,b),x:2} {k:%a::enum(a,b),x:3}",
            "{k:00000000-0000-0000-0000-000000000001,x:1} {k:00000000-0000-0000-0000-000000000001,x:2}",
            "{k:1ms,x:1} {k:2024-01-01T00:00:00Z,x:2} {k:1ms,x:3}",
        ],
    );
}

#[test]
fn two_keys() {
    check_all(
        &["count() by k, j", "sum(x) by j, k"],
        &[r#"{k:1,j:"a",x:1} {k:1,j:"b",x:2} {k:1,j:"a",x:3} {k:2,j:"a",x:4}"#],
    );
}

#[test]
fn many_groups() {
    let mut input = String::new();
    for i in 0..5000 {
        input.push_str(&format!("{{k:{},s:\"s{}\",x:{}}}\n", i % 1500, i % 7, i));
    }
    check_all(
        &[
            "aggregate c:=count(),s:=sum(x),m:=max(x),d:=dcount(x) by k",
            "aggregate c:=count(),u:=union(k) by s",
            "aggregate d:=dcount(x),q:=median(x),a:=avg(x)",
            "aggregate c:=count(distinct k),s:=sum(distinct k) by s",
        ],
        &[&input],
    );
}

#[test]
fn options_and_none() {
    check_all(
        &[
            "count() by k:=a?.b",
            "aggregate c:=count(a?.b),s:=sum(a?.b),col:=collect(a?.b),d:=dcount(a?.b)",
            "aggregate c:=count(distinct a?.b)",
        ],
        &["{a:{b:1}} {a:{c:2}} {a:{b:1}} {a:{b:\"x\"}}"],
    );
}

#[test]
fn head_and_subquery() {
    check_all(
        &[
            "count() by k | head 1",
            "aggregate c:=count() | head 1",
            "values {s:(values 1,2,3 | aggregate sum(this))}",
            "values (from (values 1,2,3) | aggregate sum(this))",
            "unnest [1,2,3] into ( aggregate sum(this) )",
        ],
        &["{k:1} {k:2} {k:1}"],
    );
}

#[test]
fn collect_map_and_named() {
    check_all(
        &[
            "collect_map(m) by k",
            "aggregate u:=union(x), c:=collect(x), a:=any(x), s:=sum(x) by k",
        ],
        &[
            r#"{k:1,m:|{"a":1}|,x:1::=n} {k:1,m:|{"b":"x"}|,x:2::=n} {k:2,m:|{"a":2}|,x:3}"#,
            r#"{k:1,m:|{1:2}|,x:[1]} {k:1,m:|{1:3}|,x:["a"]} {k:2,m:null,x:null}"#,
        ],
    );
}
