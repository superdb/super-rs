//! Function calls on DAGs built here: the framework's errors (no such
//! function, argument counts, functions not ported yet), type literals,
//! and calls nested as deeply as the parser allows.  The functions
//! themselves are tested in their modules and by the ztests.

use std::sync::Arc;

use superdb_dag as dag;
use superdb_runtime::exec::{Environment, Query};
use superdb_runtime::vio::Puller;
use superdb_vector::{to_values, unlabel};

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

/// The DAG of `from stdin | values <e>`.
fn values(e: dag::Expr) -> dag::Main {
    dag::Main {
        types: dag::TypeDefs(vec![]),
        funcs: vec![],
        materialized_defs: vec![],
        body: vec![
            file_scan(),
            dag::ValuesOp { exprs: vec![e] }.into(),
            dag::OutputOp {
                name: "main".into(),
            }
            .into(),
        ],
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

#[test]
fn no_such_function() {
    let err = run(&values(call("nosuch", vec![this()])), "1").unwrap_err();
    assert_eq!(err, "nosuch: no such function");
}

#[test]
fn argument_counts() {
    let err = run(&values(call("some", vec![])), "1").unwrap_err();
    assert_eq!(err, "some: too few arguments");
    let err = run(&values(call("some", vec![this(), this()])), "1").unwrap_err();
    assert_eq!(err, "some: too many arguments");
}

/// Get, put and deref are table functions, which aren't ported.
#[test]
fn table_functions_unsupported() {
    for tag in ["get", "put", "deref"] {
        let err = run(&values(call(tag, vec![this()])), "1").unwrap_err();
        assert_eq!(
            err,
            format!("not yet supported by the Rust runtime: function {tag}")
        );
    }
}

#[test]
fn call_on_union_and_errors() {
    let main = values(call("is_error", vec![this()]));
    let out = run(&main, "1 error(\"x\") \"a\" 1::(int64|string)").unwrap();
    assert_eq!(out, "false\ntrue\nfalse\nfalse\n");
    let main = values(call("ok", vec![this()]));
    // Values drops the none that ok makes of an error, as Go does.
    let out = run(&main, "1 error(\"x\")").unwrap();
    assert_eq!(out, "1\n");
}

#[test]
fn call_on_empty_input() {
    let main = values(call("some", vec![this()]));
    assert_eq!(run(&main, "").unwrap(), "");
}

#[test]
fn type_expr() {
    // A primitive type's ID needs no types table.
    let int64 = superdb::Primitive::Int64.id();
    let main = values(dag::TypeExpr { id: int64.into() }.into());
    assert_eq!(run(&main, "1").unwrap(), "<int64>\n");
    // A complex type's ID does.
    let main = values(dag::TypeExpr { id: 100 }.into());
    assert_eq!(
        run(&main, "1").unwrap_err(),
        "internal error: type ID 100 not resolved due to missing types table"
    );
    let main = values(dag::TypeExpr { id: -1 }.into());
    assert!(run(&main, "1").is_err());
}

#[test]
fn bad_typedefs() {
    let mut main = values(this());
    main.types = dag::TypeDefs(vec![0xff]);
    assert!(run(&main, "1").unwrap_err().starts_with("bad typedefs: "));
}

/// `values some(some(...(ok(this))...))` nested as deeply as the parser
/// allows, built and run on a thread with a default-sized stack.
#[test]
fn deep_calls() {
    std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(|| {
            let mut e = call("ok", vec![prim("1")]);
            for _ in 0..10_000 {
                e = call("is_error", vec![e]);
            }
            let main = Arc::new(values(e));
            let m = main.clone();
            let out = std::thread::Builder::new()
                .stack_size(STACK)
                .spawn(move || run(&m, "1"))
                .unwrap()
                .join()
                .unwrap();
            assert_eq!(out.unwrap(), "false\n");
        })
        .unwrap()
        .join()
        .unwrap();
}
