//! Deep recursion in user-defined functions, run on a thread with a
//! default-sized stack, as the runtime's mux pump threads have.  A call
//! nested past Go's limit (`MaxStackDepth`, 10,000) returns Go's "stack
//! overflow in function" error, and getting there must grow the stack
//! rather than overflow it, whether the recursion is direct, mutual or
//! through a subquery.  (Go has no limit on a recursion through a
//! subquery and crashes; see port/DIVERGENCES.md, "UDFs: recursion
//! through a subquery has no depth limit".)
//!
//! The DAGs are written out here, as Go's `super compile -dag` gives
//! them, so these tests don't need Go.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

const STACK: usize = 2 << 20;

fn field(name: &str) -> dag::Expr {
    dag::ThisExpr {
        chain: vec![dag::ChainElem {
            id: name.into(),
            noneish: false,
            nullish: false,
        }],
    }
    .into()
}

fn this() -> dag::Expr {
    dag::ThisExpr { chain: vec![] }.into()
}

fn prim(value: &str) -> dag::Expr {
    dag::PrimitiveExpr {
        value: value.into(),
    }
    .into()
}

fn call(tag: &str, args: Vec<dag::Expr>) -> dag::Expr {
    dag::CallExpr {
        tag: tag.into(),
        args,
    }
    .into()
}

fn binary(op: &str, lhs: dag::Expr, rhs: dag::Expr) -> dag::Expr {
    dag::BinaryExpr {
        op: op.into(),
        lhs: Some(lhs),
        rhs: Some(rhs),
    }
    .into()
}

/// `(values <e>)`, a subquery of the value it's evaluated on.
fn subquery(e: dag::Expr) -> dag::Expr {
    dag::SubqueryExpr {
        materialized: false,
        sql: false,
        body: vec![dag::ValuesOp { exprs: vec![e] }.into()],
    }
    .into()
}

fn func(tag: &str, name: &str, param: &str, body: dag::Expr) -> dag::FuncDef {
    dag::FuncDef {
        tag: tag.into(),
        name: name.into(),
        params: vec![param.into()],
        expr: Some(body),
    }
}

/// The DAG of `<funcs> values <e>` on `values 1, 2, ..., n`'s output.
fn main(funcs: Vec<dag::FuncDef>, e: dag::Expr, n: usize) -> dag::Main {
    let inputs = (1..=n).map(|k| prim(&k.to_string())).collect();
    dag::Main {
        types: dag::TypeDefs(vec![]),
        funcs,
        materialized_defs: vec![],
        body: vec![
            dag::NullScan {}.into(),
            dag::ValuesOp { exprs: inputs }.into(),
            dag::ValuesOp { exprs: vec![e] }.into(),
            dag::OutputOp {
                name: "main".into(),
            }
            .into(),
        ],
    }
}

/// Runs `main` on a thread with a default-sized stack and returns its
/// output as SUP lines.
fn run_small(main: dag::Main) -> Vec<String> {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            let env = Environment::new();
            let rctx = superdb_runtime::Context::new(superdb::Context::new());
            let mut q = Query::new(&rctx, Arc::new(env), &main).unwrap();
            let mut f = superdb::sup::Formatter::new();
            let mut out = Vec::new();
            while let Some(vec) = q.pull(false).unwrap() {
                if let (Some(vec), _) = unlabel(&vec) {
                    for v in to_values(vec).unwrap() {
                        out.push(f.format(&v));
                    }
                }
            }
            out
        })
        .unwrap()
        .join()
        .unwrap()
}

fn overflow(name: &str, n: usize) -> Vec<String> {
    vec![format!("error(\"stack overflow in function \\\"{name}\\\"\")"); n]
}

/// `fn loop(v): loop(v+1) values loop(this)`.
#[test]
fn direct() {
    let body = call("0", vec![binary("+", field("v"), prim("1"))]);
    let funcs = vec![func("0", "loop", "v", body)];
    let got = run_small(main(funcs, call("0", vec![this()]), 3));
    assert_eq!(got, overflow("loop", 3));
}

/// `fn ping(v): pong(v) fn pong(v): ping(v) values ping(this)`.
#[test]
fn mutual() {
    let funcs = vec![
        func("0", "ping", "v", call("1", vec![field("v")])),
        func("1", "pong", "v", call("0", vec![field("v")])),
    ];
    let got = run_small(main(funcs, call("0", vec![this()]), 3));
    // Go counts each function's open calls; ping, called first, reaches
    // the limit first.
    assert_eq!(got, overflow("ping", 3));
}

/// `fn b(k): (values b(k+1)) values b(this)`: each call runs a subquery
/// that calls the function again.  (Go crashes.)
#[test]
fn through_subquery() {
    let body = subquery(call("0", vec![binary("+", field("k"), prim("1"))]));
    let funcs = vec![func("0", "b", "k", body)];
    let got = run_small(main(funcs, call("0", vec![this()]), 2));
    assert_eq!(got, overflow("b", 2));
}

/// A recursion that ends just inside the limit returns its value:
/// `fn down(k): k <= 1 ? k : down(k-1) values down(this)` on 10,000,
/// whose deepest call is the 10,000th.
#[test]
fn at_limit() {
    let body = dag::CondExpr {
        cond: Some(binary("<=", field("k"), prim("1"))),
        then: Some(field("k")),
        r#else: Some(call("0", vec![binary("-", field("k"), prim("1"))])),
    }
    .into();
    let funcs = vec![func("0", "down", "k", body)];
    let e = call("0", vec![prim("10000")]);
    assert_eq!(run_small(main(funcs.clone(), e, 1)), ["1"]);
    let e = call("0", vec![prim("10001")]);
    assert_eq!(run_small(main(funcs, e, 1)), overflow("down", 1));
}
