//! The parser's bounds on time and stack, which Go's parser lacks (see
//! port/DIVERGENCES.md): it must never overflow the stack, whatever
//! thread it runs on, it must stop at [`parser::MAX_DEPTH`] levels of
//! nesting with an error, and its time must not grow exponentially, or
//! quadratically, with the nesting.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use superdb_compiler::parser;

/// The text of a query nesting `shape` `n` times.
fn nested(shape: &str, n: usize) -> String {
    let (open, mid, close) = match shape {
        "parens" => ("(", "1", ")"),
        "arrays" => ("[", "1", "]"),
        "parenthesized arrays" => ("([", "1", "])"),
        "records" => ("{a:", "1", "}"),
        "calls" => ("f(", "1", ")"),
        "subqueries" => ("(select ", "1", ")"),
        "from" => ("from (", "values 1", ")"),
        "not" => ("!", "x", ""),
        "minus" => ("- ", "x", ""),
        "fstrings" => ("f\"{", "1", "}\""),
        "pipes" => ("(", "pass", ")"),
        "array types" => ("[", "int64", "]"),
        "record types" => ("{a:", "int64", "}"),
        "derefs" => ("", "a", ".b"),
        "sums" => ("", "1", "+1"),
        "ors" => ("", "x", " or x"),
        _ => panic!("unknown shape {shape}"),
    };
    let body = format!("{}{mid}{}", open.repeat(n), close.repeat(n));
    match shape {
        "from" => body,
        "pipes" => format!("values 1 | {body}"),
        "array types" | "record types" => format!("values <{body}>"),
        "derefs" | "sums" | "ors" => format!("values {mid}{}", close.repeat(n)),
        _ => format!("values {body}"),
    }
}

/// Parses `text` on a new thread with a 2 MB stack (the default of
/// `std::thread::spawn` and of tokio's workers) and returns the error, if
/// any, or panics after `limit`.
///
/// The AST is leaked: its `Drop`, derived over boxed nodes, recurses,
/// and a few thousand levels of some shapes overflow a 2 MB stack in a
/// debug build.  That's the AST's to fix (see port/DIVERGENCES.md).
fn parse_on_small_stack(text: String, limit: Duration) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let r = match parser::parse_text(&text) {
                Ok(ast) => {
                    std::mem::forget(ast);
                    None
                }
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(r);
        })
        .unwrap();
    match rx.recv_timeout(limit) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("parse took longer than {limit:?}"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("parser thread panicked"),
    }
}

const SHAPES: &[&str] = &[
    "parens",
    "arrays",
    "records",
    "calls",
    "subqueries",
    "from",
    "not",
    "minus",
    "derefs",
    "sums",
    "ors",
];

#[test]
fn deep_nesting_parses_on_a_small_stack() {
    // Without growing the stack, a debug build on a 2 MB stack overflows
    // (and aborts the process) at a few hundred levels.  `from (` is a
    // parse error in Go and Rust alike.
    for shape in SHAPES {
        let err = parse_on_small_stack(nested(shape, 3000), Duration::from_secs(60));
        match *shape {
            "from" => assert!(err.unwrap().starts_with("parse error"), "{shape}"),
            _ => assert_eq!(err, None, "{shape}"),
        }
    }
}

#[test]
fn nesting_beyond_the_limit_is_an_error() {
    for shape in SHAPES {
        let n = 2 * parser::MAX_DEPTH;
        let text = nested(shape, n);
        let err = parse_on_small_stack(text.clone(), Duration::from_secs(60))
            .unwrap_or_else(|| panic!("{shape}: no error"));
        let first = err.lines().next().unwrap();
        let prefix = format!("{} at line 1, column ", parser::DEPTH_ERROR);
        let col: usize = first
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(':'))
            .unwrap_or_else(|| panic!("{shape}: {first}"))
            .parse()
            .unwrap();
        // The error is where the limit was exceeded, part way into the
        // nesting.
        assert!(
            col > parser::MAX_DEPTH && col < text.len(),
            "{shape}: {first}"
        );
    }
}

/// The time to parse `shape` nested `n` times, the best of three.
fn time(shape: &str, n: usize) -> Duration {
    (0..3)
        .map(|_| {
            let t = Instant::now();
            parse_on_small_stack(nested(shape, n), Duration::from_secs(60));
            t.elapsed()
        })
        .min()
        .unwrap()
}

#[test]
fn backtracking_is_not_exponential() {
    // In Go, and in a faithful translation, each level of these takes two
    // to four times as long as the one inside it: 30 levels would take
    // days.
    for shape in ["fstrings", "pipes", "array types", "record types"] {
        let err = parse_on_small_stack(nested(shape, 30), Duration::from_secs(10));
        assert_eq!(err, None, "{shape}");
    }
}

#[test]
fn time_is_linear_in_nesting() {
    // Quadratic time (as when each level copies the levels inside it)
    // would make eight times the nesting take 64 times as long.
    for shape in [
        "parens",
        "arrays",
        "parenthesized arrays",
        "records",
        "calls",
        "subqueries",
        "derefs",
    ] {
        let small = time(shape, 500);
        let big = time(shape, 4000);
        assert!(
            big < small * 24 + Duration::from_millis(20),
            "{shape}: 500 levels take {small:?}, 4000 take {big:?}"
        );
    }
}
