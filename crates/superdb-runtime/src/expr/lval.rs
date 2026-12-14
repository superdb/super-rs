//! Lvals, the field paths on the left of an assignment that rename takes
//! (Go's `runtime/sam/expr/lval.go`, evaluated on vectors here).

use superdb::Value;
use superdb_vector::types::Type;
use superdb_vector::{APPLY_NONE, Any, to_value};

use super::{BoxEval, apply_all, cast};
use crate::context::Context;

/// An element of an lval's path (Go's `LvalElem`).
pub enum LvalElem {
    /// A field name (Go's `StaticLvalElem`).
    Static(String),
    /// An expression whose value, as a string, is the field name, as in
    /// `this[x]` (Go's `ExprLvalElem`).
    Expr(BoxEval),
}

/// A path of fields that may be computed from the value (Go's `Lval`).
pub struct Lval {
    /// The elements of the path.
    pub elems: Vec<LvalElem>,
}

impl Lval {
    /// Go's `NewLval`.
    pub fn new(elems: Vec<LvalElem>) -> Lval {
        Lval { elems }
    }

    /// Go's `Path`: the path, if all its elements are static.
    pub fn path(&self) -> Option<Vec<String>> {
        self.elems
            .iter()
            .map(|e| match e {
                LvalElem::Static(name) => Some(name.clone()),
                LvalElem::Expr(_) => None,
            })
            .collect()
    }

    /// Go's `Eval`, for each value of `this`: the path of each value, or
    /// the error that computing it gave.
    pub fn eval(&mut self, rctx: &Context, this: &Any) -> Vec<Result<Vec<String>, String>> {
        let n = this.len() as usize;
        let mut paths: Vec<Result<Vec<String>, String>> = vec![Ok(Vec::new()); n];
        for elem in &mut self.elems {
            match elem {
                LvalElem::Static(name) => {
                    for p in paths.iter_mut().flatten() {
                        p.push(name.clone());
                    }
                }
                LvalElem::Expr(e) => {
                    let names = eval_names(rctx, e, this);
                    for (p, name) in paths.iter_mut().zip(names) {
                        if let Ok(path) = p {
                            match name {
                                Ok(name) => path.push(name),
                                Err(err) => *p = Err(err),
                            }
                        }
                    }
                }
            }
        }
        paths
    }
}

/// Go's `ExprLvalElem.Eval` for each value of `this`: the value of `e` if
/// it's a string, else the value cast to a string.  An error value gives
/// its message as an error, and a value that doesn't cast to a string gives
/// "field reference is not a string".
fn eval_names(rctx: &Context, e: &mut BoxEval, this: &Any) -> Vec<Result<String, String>> {
    let vec = e.eval(this);
    let casted = apply_all(
        APPLY_NONE,
        |vecs| cast::to(rctx, &vecs[0], &Type::STRING),
        vec![vec.clone()],
    );
    (0..vec.len())
        .map(|slot| {
            let val = to_value(&vec, slot).map_err(|e| e.to_string())?;
            match deref(&val) {
                Value::Error(inner) => Err(lval_err(inner)),
                Value::Missing => Err("missing".to_string()),
                Value::String(s) => Ok(s.clone()),
                _ => match to_value(&casted, slot).as_ref().map(deref) {
                    Ok(Value::String(s)) => Ok(s.clone()),
                    // Go's AsString of a null string.
                    Ok(Value::Null) => Ok(String::new()),
                    _ => Err("field reference is not a string".to_string()),
                },
            }
        })
        .collect()
}

/// The value under any named and union types.
fn deref(mut v: &Value) -> &Value {
    loop {
        v = match v {
            Value::Named(_, x) | Value::Union(_, x) => x,
            _ => return v,
        }
    }
}

/// Go's `lvalErr`: the message of an error whose value is `inner`.
fn lval_err(inner: &Value) -> String {
    match deref(inner) {
        Value::String(s) => s.clone(),
        _ => superdb::sup::format_value(inner),
    }
}

/// Go's `CheckRenameField`: a field can be renamed only within its own
/// record, so `src` and `dst` must differ only in their last names.
pub fn check_rename_field(src: &[String], dst: &[String]) -> Result<(), String> {
    if src.len() != dst.len() {
        return Err(format!(
            "left-hand side and right-hand side must have the same depth ({} vs {})",
            src.join("."),
            dst.join(".")
        ));
    }
    for i in 0..src.len().saturating_sub(1) {
        if src[i] != dst[i] {
            return Err(format!(
                "cannot rename {} to {} (differ in {} vs {})",
                src.join("."),
                dst.join("."),
                src[i],
                dst[i]
            ));
        }
    }
    Ok(())
}
