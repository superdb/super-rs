//! The Rust parser against Go's on every query in super's test corpus
//! (PORT.md's `--diff-ast`): the ztest and book queries, the lines of
//! `compiler/parser/valid.spq` and `invalid.spq`, and the lines of
//! `data/extra.spq` (see `ast_corpus.rs`).
//!
//! For a query that Go's `super compile -f bsup` parses, the Rust parser
//! must produce the same AST, compared as `superdb::Value`s through
//! `ast::marshal`, locations included.  For one that Go rejects, the Rust
//! parser must reject it with the same error message (which includes its
//! position), except where Go panics (see port/DIVERGENCES.md), where it
//! must only reject it.
//!
//! It runs `$SUPER` on the queries in `$SUPER_SRC` (default
//! `~/repo/super-pin`).  Without `SUPER` it reports that it skipped and
//! passes.

#[allow(dead_code)] // `may_fail` isn't used here.
mod corpus;

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use superdb::Value;
use superdb_compiler::{ast, parser};

macro_rules! report {
    ($($arg:tt)*) => {
        { let _ = writeln!(std::io::stderr(), $($arg)*); }
    };
}

#[derive(Clone, Debug)]
enum Outcome {
    /// Same AST.
    SameAst,
    /// Both reject it with the same message.
    SameError,
    /// Go panics; Rust rejects it.
    GoPanics(String),
    /// Anything else, with its category and details.
    Mismatch(&'static str, String),
}

#[test]
fn parser_matches_go() {
    let Some((sup, queries)) = setup("parser_matches_go") else {
        return;
    };
    let texts: Vec<&str> = queries.iter().map(|q| q.text.as_str()).collect();
    let sources: Vec<&str> = queries.iter().map(|q| q.source.as_str()).collect();
    check(&sup, &texts, &sources, "parser_corpus");
}

/// Syntax errors in the corpus are few (Go rejects only a handful of its
/// queries), so this checks the parser's errors, and more ASTs, on
/// variants of each corpus query: cut at a third and at two thirds of its
/// length, and with a stray `)` in the middle.
#[test]
fn mutated_queries_match_go() {
    let Some((sup, queries)) = setup("mutated_queries_match_go") else {
        return;
    };
    let mut seen = std::collections::HashSet::new();
    let mut texts = Vec::new();
    let mut sources = Vec::new();
    for q in &queries {
        let t = q.text.as_str();
        let at = |k: usize| {
            let mut i = t.len() * k / 6;
            while !t.is_char_boundary(i) {
                i -= 1;
            }
            i
        };
        let variants = [
            (t[..at(2)].to_string(), "cut at 1/3"),
            (t[..at(4)].to_string(), "cut at 2/3"),
            (format!("{})){}", &t[..at(3)], &t[at(3)..]), "')' in middle"),
        ];
        for (v, how) in variants {
            if !v.trim().is_empty() && !v.starts_with('-') && seen.insert(v.clone()) {
                texts.push(v);
                sources.push(format!("{} ({how})", q.source));
            }
        }
    }
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
    check(&sup, &texts, &sources, "parser_corpus (mutated)");
}

/// Returns `$SUPER` and the corpus, or `None` if `SUPER` isn't set.
fn setup(test: &str) -> Option<(std::ffi::OsString, Vec<corpus::Query>)> {
    let Some(sup) = std::env::var_os("SUPER") else {
        report!("SKIPPED parser_corpus::{test}: SUPER is not set");
        return None;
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
        &src.join("compiler/parser/invalid.spq"),
        "compiler/parser/invalid.spq",
    ));
    Some((sup, queries))
}

/// Compares the Rust parser with Go's on each of `texts` and fails if any
/// differ.
fn check(sup: &std::ffi::OsStr, texts: &[&str], sources: &[&str], name: &str) {
    let results = Mutex::new(vec![None; texts.len()]);
    let next = Mutex::new(0);
    let nthreads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    std::thread::scope(|s| {
        for _ in 0..nthreads {
            // The parser recurses deeply on nested expressions.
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
                        let r = compare(sup, q);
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
    let same_ast = count(&|r| matches!(r, Outcome::SameAst));
    let same_err = count(&|r| matches!(r, Outcome::SameError));
    let panics = count(&|r| matches!(r, Outcome::GoPanics(_)));
    let mut mismatches = Vec::new();
    let mut by_category = std::collections::BTreeMap::<&str, usize>::new();
    for ((text, source), r) in texts.iter().zip(sources).zip(&results) {
        match r {
            Outcome::GoPanics(why) => report!("  go panics {source}: {why}"),
            Outcome::Mismatch(cat, why) => {
                *by_category.entry(cat).or_default() += 1;
                mismatches.push(format!("{source} [{cat}]: {why}\n  query: {text:?}"));
            }
            _ => {}
        }
    }
    report!(
        "{name}: {} queries: {} same AST, {} same error, {} Go panics \
         (Rust rejects), {} mismatches {:?}",
        texts.len(),
        same_ast,
        same_err,
        panics,
        mismatches.len(),
        by_category
    );
    assert!(same_ast > 0, "no query matched");
    assert!(
        mismatches.is_empty(),
        "{} of {} queries mismatched:\n{}",
        mismatches.len(),
        texts.len(),
        mismatches.join("\n")
    );
}

fn compare(sup: &std::ffi::OsStr, query: &str) -> Outcome {
    if query.starts_with('-') {
        return Outcome::Mismatch("harness", "query starts with '-'".into());
    }
    let out = Command::new(sup)
        .args(["compile", "-f", "bsup", query])
        .output()
        .expect("running $SUPER");
    let rust = parser::parse_text(query);
    if !out.status.success() {
        let go_err = String::from_utf8_lossy(&out.stderr).into_owned();
        return match rust {
            Ok(_) if go_err.starts_with("panic:") => Outcome::Mismatch(
                "Go panics, Rust accepts",
                go_err.lines().next().unwrap().to_string(),
            ),
            Ok(_) => Outcome::Mismatch("Go rejects, Rust accepts", go_err),
            Err(_) if go_err.starts_with("panic:") => {
                Outcome::GoPanics(go_err.lines().next().unwrap().to_string())
            }
            Err(e) => {
                let rust_err = format!("{e}\n");
                if rust_err == go_err {
                    Outcome::SameError
                } else {
                    Outcome::Mismatch(
                        "different errors",
                        format!("\n  go:   {go_err:?}\n  rust: {rust_err:?}"),
                    )
                }
            }
        };
    }
    let mut r = superdb::bsup::Reader::new(&out.stdout[..]);
    let go_val = match r.next_value() {
        Ok(Some(v)) => v,
        _ => return Outcome::Mismatch("harness", "reading Go's BSUP".into()),
    };
    let rust = match rust {
        Ok(ast) => ast,
        Err(e) => return Outcome::Mismatch("Go accepts, Rust rejects", e.to_string()),
    };
    let rust_val = ast::marshal(rust.parsed());
    if rust_val == go_val {
        return Outcome::SameAst;
    }
    let (path, g, r) = first_difference(&go_val, &rust_val, String::new());
    Outcome::Mismatch(
        "different ASTs",
        format!("at {path}:\n  go:   {g}\n  rust: {r}"),
    )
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
        (Value::Array(_, xa), Value::Array(_, xb)) if xa.len() == xb.len() => {
            for (i, (x, y)) in xa.iter().zip(xb).enumerate() {
                if x != y {
                    return first_difference(x, y, format!("{path}[{i}]"));
                }
            }
        }
        (Value::Union(_, x), Value::Union(_, y)) if x != y => {
            return first_difference(x, y, path);
        }
        _ => {}
    }
    (path, a.to_string(), b.to_string())
}
