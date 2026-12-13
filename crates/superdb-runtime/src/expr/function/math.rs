//! Go's `runtime/expr/function` math.go, time.go, datepart.go, datepartfuncs.go, networkof.go, cidrmatch.go.  Not ported yet.

use std::sync::Arc;

use super::Spec;
use crate::context::Context;

/// The function `name` if it's one of this module's.
pub(super) fn lookup(_rctx: &Arc<Context>, _name: &str) -> Option<Spec> {
    None
}
