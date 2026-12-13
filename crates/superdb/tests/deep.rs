//! Values and types nested up to `MAX_DEPTH` levels go through each part
//! of the crate (SUP, BSUP row and column frames, and the walks of values
//! and types) on a thread with a small stack, without overflowing it.

use superdb::bsup::{Reader, Writer, WriterOptions};
use superdb::sup::{parse_value, Formatter};
use superdb::{Context, Value, MAX_DEPTH};

/// The depth of the deep values: as deep as Go's BSUP column frames
/// allow (each level is a vector, and the leaf is one more).
const DEPTH: usize = MAX_DEPTH - 2;

fn nest(open: &str, leaf: &str, close: &str, n: usize) -> String {
    open.repeat(n) + leaf + &close.repeat(n)
}

fn cases() -> Vec<(&'static str, String)> {
    vec![
        ("arrays", nest("[", "1", "]", DEPTH)),
        ("records", nest("{a:", "1", "}", DEPTH)),
        ("errors", nest("error(", "1", ")", DEPTH)),
        ("sets", nest("set[", "1", "]", DEPTH)),
        (
            "array type",
            format!("<{}>", nest("[", "int64", "]", DEPTH)),
        ),
        (
            "record type",
            format!("<{}>", nest("{a:", "int64", "}", DEPTH)),
        ),
    ]
}

fn read_all(bytes: &[u8]) -> Vec<Value> {
    let mut r = Reader::new(bytes);
    let mut out = Vec::new();
    while let Some(v) = r.next_value().unwrap() {
        out.push(v);
    }
    out
}

fn write_all(vals: &[Value], column_frames: bool) -> Vec<u8> {
    let opts = WriterOptions {
        column_frames,
        ..WriterOptions::default()
    };
    let mut w = Writer::with_options(Vec::new(), opts);
    for v in vals {
        w.write_value(v).unwrap();
    }
    w.finish().unwrap()
}

fn deep(name: &str, text: &str) {
    let sctx = Context::new();
    let v = parse_value(&sctx, text).expect(name);
    assert_eq!(Formatter::new().format(&v), text, "{name}");
    assert_eq!(v.to_string(), text, "{name}");
    let copy = v.clone();
    assert!(copy == v, "{name}");
    // Debug shows an array's element type at each level, so its output is
    // quadratic in the depth of arrays and sets.
    if !matches!(name, "arrays" | "sets") {
        assert!(!format!("{v:?}").is_empty());
    }
    let t = v.typ(&sctx);
    assert!(v.has_type(&t));
    assert!(!t.to_string().is_empty());
    assert!(v.defuse(&sctx) == v, "{name}");
    for column_frames in [false, true] {
        let bytes = write_all(std::slice::from_ref(&v), column_frames);
        let vals = read_all(&bytes);
        assert_eq!(vals.len(), 1, "{name} in column frames: {column_frames}");
        // The values are compared as SUP, since comparing types of two
        // contexts compares their type values, which takes time quadratic
        // in the depth here.
        let got = Formatter::new().format(&vals[0]);
        assert!(got == text, "{name} in column frames: {column_frames}");
        drop(vals);
    }
    drop(copy);
    drop(t);
    drop(sctx);
    drop(v);
}

fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deep_values() {
    for (name, text) in cases() {
        on_small_stack(move || deep(name, &text));
    }
}

/// Deeper input is an error, not a stack overflow.
#[test]
fn too_deep() {
    on_small_stack(|| {
        let sctx = Context::new();
        let text = nest("[", "1", "]", MAX_DEPTH + 1);
        assert!(parse_value(&sctx, &text).is_err());
    });
}
