//! The optimizer on the deepest and longest queries the parser accepts:
//! it must not overflow the stack on a thread with a 2 MB stack, and its
//! time must grow no faster than the query (see semantic_limits.rs for
//! the semantic pass alone).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use superdb_compiler::{compiler, parser};

/// A query nesting `shape` `n` times.  The innermost text refers to the
/// input, so constant evaluation doesn't fold it.
fn nested(shape: &str, n: usize) -> String {
    const PIPE: &str = "from 'x.json' | values ";
    const SCAN: &str = "from 'x.json' | where ";
    let (prefix, open, mid, close, suffix) = match shape {
        "sql subqueries" => ("select ", "(select ", "1", ")", ""),
        "joins" => (
            "select * from (values {a:1}) as t0 ",
            "join (values {a:1}) as t on true ",
            "",
            "",
            "",
        ),
        "file joins" => (
            "from 'a.json' ",
            "| join (from 'b.json') on left.x=right.y | values {x:left.x} ",
            "",
            "",
            "| where x==1",
        ),
        "pipeline" => ("from 'x.json' ", "| where a==1 ", "", "", "| values b"),
        "values pipeline" => ("from 'x.json' ", "| values {a:a.b,b:a} ", "", "", ""),
        "sorts" => ("from 'x.json' ", "| sort a | head 1 ", "", "", ""),
        "forks" => (
            "from 'x.json' | ",
            "fork (",
            "where a==1",
            ") (where b==2)",
            "",
        ),
        "subquery pipes" => ("values ", "(values 1 | values ", "this", ")", ""),
        "scan ands" => (SCAN, "", "a==1", " and b.c>2", ""),
        "scan ors" => (SCAN, "", "a==1", " or a<2", ""),
        "scan parens" => (SCAN, "(", "a like 'x%'", ")", ""),
        "scan nots" => (SCAN, "!", "a==1", "", ""),
        "scan derefs" => (SCAN, "", "a", ".r", "==1"),
        "scan records" => ("from 'x.json' | values ", "{a:", "a", "}", ""),
        "scan calls" => (SCAN, "upper(", "s", ")=='A'", ""),
        _ => {
            let (open, mid, close) = shape_parts(shape);
            (PIPE, open, mid, close, "")
        }
    };
    format!("{prefix}{}{mid}{}{suffix}", open.repeat(n), close.repeat(n))
}

/// The parts of a pipe query nesting `shape`: the opening text of each
/// level, the innermost text and the closing text of each level.
fn shape_parts(shape: &str) -> (&'static str, &'static str, &'static str) {
    match shape {
        "arrays" => ("[", "x", "]"),
        "records" => ("{a:", "x", "}"),
        "spreads" => ("{...", "r", "}"),
        "calls" => ("upper(", "s", ")"),
        "not" => ("!", "b", ""),
        "derefs" => ("", "r", ".r"),
        "sums" => ("", "x", "+x"),
        "ors" => ("", "b", " or b"),
        "conds" => ("b ? x : (", "x", ")"),
        "subqueries" => ("(values ", "x", ")"),
        "lambdas" => ("map([1], lambda y:", "y", ")"),
        _ => panic!("unknown shape {shape}"),
    }
}

const SHAPES: &[&str] = &[
    "arrays",
    "records",
    "spreads",
    "calls",
    "not",
    "derefs",
    "sums",
    "ors",
    "conds",
    "subqueries",
    "lambdas",
    "sql subqueries",
    "joins",
    "file joins",
    "pipeline",
    "values pipeline",
    "sorts",
    "forks",
    "subquery pipes",
    "scan ands",
    "scan ors",
    "scan parens",
    "scan nots",
    "scan derefs",
    "scan records",
    "scan calls",
];

/// The shapes whose optimization takes time quadratic in their depth, in
/// Go as in Rust: the dead-field pass runs once per level of nested SQL
/// subqueries, the demand for a chain of joins nests a level per join
/// and merging a chain of values operators composes their expressions.
const QUADRATIC: &[&str] = &["sql subqueries", "joins", "file joins", "values pipeline"];

/// Compiles and optimizes `text` on a thread with a 2 MB stack, with
/// `parallel` paths if it's more than 1, and drops the DAG there.
/// Returns how long it took, or None if `text` doesn't parse or analyze.
fn optimize_on_small_stack(text: String, parallel: usize) -> Option<Duration> {
    optimize_on_stack(text, parallel, 2 << 20)
}

/// optimize_on_small_stack on a stack of `size` bytes.
fn optimize_on_stack(text: String, parallel: usize, size: usize) -> Option<Duration> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(size)
        .spawn(move || {
            let Ok(ast) = parser::parse_text(&text) else {
                tx.send(None).unwrap();
                return;
            };
            let env = compiler::Environment {
                dynamic: true,
                ..Default::default()
            };
            let Ok(mut main) = compiler::analyze(&ast, &env, false) else {
                tx.send(None).unwrap();
                return;
            };
            let start = Instant::now();
            // An error is fine: no panic and no overflow is the test.
            let _ = compiler::optimize(&mut main, &env, parallel);
            let elapsed = start.elapsed();
            drop(main);
            tx.send(Some(elapsed)).unwrap();
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(300))
        .expect("optimizing took too long")
}

#[test]
fn deepest_queries_optimize_on_a_small_stack() {
    for shape in SHAPES.iter().filter(|s| !QUADRATIC.contains(s)) {
        // The deepest nesting the semantic pass accepts for the shape,
        // within a factor of two.  (The semantic pass overflows the stack
        // dropping the scopes of thousands of nested lambdas, so they're
        // tested less deep.)
        let max = if *shape == "lambdas" {
            1000
        } else {
            parser::MAX_DEPTH
        };
        let mut n = max;
        while optimize_on_small_stack(nested(shape, n), 1).is_none() {
            n /= 2;
            assert!(n > 0, "{shape}: no depth analyzes");
        }
        assert!(n >= max / 16, "{shape}: only {n} levels analyze");
    }
}

/// The quadratic shapes are too slow to optimize at the deepest nesting,
/// so they're optimized less deep on a stack small enough to overflow
/// without the optimizer's stack growth.
#[test]
fn quadratic_queries_optimize_on_a_tiny_stack() {
    for shape in QUADRATIC {
        assert!(
            optimize_on_stack(nested(shape, 500), 1, 128 << 10).is_some(),
            "{shape}: doesn't analyze"
        );
    }
}

#[test]
fn deep_queries_parallelize_on_a_small_stack() {
    for shape in [
        "pipeline",
        "values pipeline",
        "sorts",
        "forks",
        "file joins",
    ] {
        assert!(
            optimize_on_small_stack(nested(shape, 1000), 4).is_some(),
            "{shape}: doesn't analyze"
        );
    }
}

/// Optimizing a query four times as deep takes about four times as long,
/// not sixteen, except for the shapes that are quadratic in Go too.
#[test]
fn optimizer_time_is_linear() {
    for shape in SHAPES.iter().filter(|s| !QUADRATIC.contains(s)) {
        let time = |n| optimize_on_small_stack(nested(shape, n), 1);
        // See deepest_queries_optimize_on_a_small_stack for lambdas.
        let n = if *shape == "lambdas" { 250 } else { 1000 };
        let (Some(small), Some(large)) = (time(n), time(4 * n)) else {
            panic!("{shape}: doesn't analyze");
        };
        // Allow noise on fast runs.
        let limit = small * 10 + Duration::from_millis(200);
        assert!(
            large <= limit,
            "{shape}: {n} levels take {small:?}, {} take {large:?}",
            4 * n
        );
    }
}
