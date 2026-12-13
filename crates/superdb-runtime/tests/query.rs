//! Queries on DAGs built here, so these tests need no Go `super`.  They
//! cover what the ztests can't: inputs and expressions nested as deeply
//! as the readers and the parser allow, run on threads with the default
//! 2 MiB stack, and stopping a query.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{Any, to_values, unlabel};

/// A thread's default stack, where the mux runs operators.
const STACK: usize = 2 << 20;

fn file_scan() -> dag::Op {
    dag::FileScan {
        paths: vec!["stdio:stdin".into()],
        formats: vec!["auto".into()],
        delim: String::new(),
        pushdown: dag::Pushdown {
            has_projection: false,
            projection: vec![],
            type_projection: vec![],
            assert_projection: vec![],
            data_filter: None,
            meta_filter: None,
            search_filter: None,
            unordered: false,
        },
        r#type: String::new(),
    }
    .into()
}

fn output() -> dag::Op {
    dag::OutputOp {
        name: "main".into(),
    }
    .into()
}

fn main_of(body: Vec<dag::Op>) -> dag::Main {
    dag::Main {
        types: dag::TypeDefs(vec![]),
        funcs: vec![],
        materialized_defs: vec![],
        body,
    }
}

/// Runs `main` on `input` and returns its output as SUP, one value per
/// line, or its error.
fn run(main: &dag::Main, input: &str) -> Result<String, String> {
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.as_bytes().to_vec());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let mut q = Query::new(&rctx, Arc::new(env), main).map_err(|e| e.to_string())?;
    let mut f = superdb::sup::Formatter::new();
    let mut out = String::new();
    while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
        if let (Some(vec), _) = unlabel(&vec) {
            for v in to_values(vec).map_err(|e| e.to_string())? {
                out.push_str(&f.format(&v));
                out.push('\n');
            }
        }
    }
    Ok(out)
}

/// Runs `f` on a thread with a default-sized stack.
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

/// Values nested as deeply as the SUP reader takes (10,000 levels,
/// counting the innermost value) and JSON as deeply as the JSON reader
/// takes (4,096) pass through a query.
#[test]
fn deep_input() {
    let n = 9_999;
    let cases = [
        format!("{}1{}", "[".repeat(n), "]".repeat(n)),
        format!("{}1{}", "{a:".repeat(n), "}".repeat(n)),
        format!("{}1{}", "{a?:".repeat(9_000), "}".repeat(9_000)),
        format!("{}1{}", "[".repeat(4_095), "]".repeat(4_095)),
        format!("{}1{}", "{\"a\":".repeat(4_095), "}".repeat(4_095)),
    ];
    for (i, input) in cases.into_iter().enumerate() {
        let got = on_small_stack(move || {
            let main = main_of(vec![file_scan(), output()]);
            run(&main, &input).map(|out| (out.len(), input.len()))
        });
        let (out, input) = got.unwrap_or_else(|e| panic!("case {i}: {e}"));
        // SUP output of a JSON object loses the quotes around "a".
        assert!(
            out > 0 && out <= input + 1,
            "case {i}: {out} bytes of output"
        );
    }
}

/// `where this == 1 or this == 1 or ...`, nested as deeply as the parser
/// allows, builds, runs and drops.  (The DAG itself is built and dropped
/// on a large stack: superdb-dag recurses without growing it.)
#[test]
fn deep_expression() {
    let terms = 10_000;
    let big = std::thread::Builder::new().stack_size(512 << 20);
    big.spawn(move || {
        let eq = || -> dag::Expr {
            dag::BinaryExpr {
                op: "==".into(),
                lhs: Some(dag::ThisExpr { chain: vec![] }.into()),
                rhs: Some(dag::PrimitiveExpr { value: "1".into() }.into()),
            }
            .into()
        };
        let mut e = eq();
        for _ in 1..terms {
            e = dag::BinaryExpr {
                op: "or".into(),
                lhs: Some(e),
                rhs: Some(eq()),
            }
            .into();
        }
        let filter = dag::FilterOp { expr: Some(e) }.into();
        let main = Arc::new(main_of(vec![file_scan(), filter, output()]));
        let m = main.clone();
        let out = on_small_stack(move || run(&m, "1 2 1"));
        assert_eq!(out.unwrap(), "1\n1\n");
    })
    .unwrap()
    .join()
    .unwrap();
}

/// `pull(true)` stops a query, as Go's `Query.Pull` does: it cancels
/// it, so the query returns no more values.
#[test]
fn done_cancels() {
    let input: String = (0..1000).map(|i| format!("{i} ")).collect();
    let mut env = Environment::new();
    env.add_source("stdio:stdin", input.into_bytes());
    let rctx = superdb_runtime::Context::new(superdb::Context::new());
    let main = main_of(vec![file_scan(), output()]);
    let mut q = Query::new(&rctx, Arc::new(env), &main).unwrap();
    let first: Option<Any> = q.pull(false).unwrap();
    assert!(first.is_some());
    for _ in 0..3 {
        let res = q.pull(true);
        assert!(!matches!(res, Ok(Some(_))), "pull(true) returned a vector");
    }
    assert!(rctx.err().is_err(), "the query wasn't canceled");
}
