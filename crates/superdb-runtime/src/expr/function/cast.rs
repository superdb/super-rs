//! Go's `runtime/expr/function` cast.go.  Not ported yet.

use std::sync::Arc;

use super::Spec;
use crate::context::Context;

/// The function `name` if it's one of this module's.
pub(super) fn lookup(_rctx: &Arc<Context>, _name: &str) -> Option<Spec> {
    None
}

/// Go's `expr.NewLiteralCast`: a cast of `expr` to the type (or type
/// name) `typ`, a literal.  Gives `expr` back if `typ` isn't one, so that
/// the cast is compiled as a call of the cast function.
pub fn new_literal_cast(
    _rctx: &Arc<Context>,
    expr: crate::expr::BoxEval,
    _typ: &superdb::Value,
) -> std::result::Result<crate::expr::BoxEval, crate::expr::BoxEval> {
    Err(expr)
}
