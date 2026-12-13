//! Functions on types and on errors, options and other special values
//! (Go's `runtime/expr/function` `types.go`, `typecons.go`, `some.go`,
//! `ok.go`, `under.go`, `unwrap.go`, `optionize.go`, `sumtype.go`,
//! `nullif.go`, `coalesce.go`, `has.go`, `len.go`, `hash.go` and
//! `uuid.go`).

use std::sync::Arc;

use superdb_vector::{
    APPLY_NONE, Any, ApplyOpt, Const, Error as ErrorVec, Kind, NoneVec, OptionVec,
};

use super::{Function, Spec};
use crate::context::Context;
use crate::expr::{Evaluator, SuperDefuse, apply_all};

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    Some(match name {
        "is_error" => Spec::unary(IsErr),
        "ok" => Spec::unary(Ok::new(rctx)),
        "some" => Spec::unary(Some_::new(rctx)),
        _ => return None,
    })
}

/// Go's `IsErr`.
pub struct IsErr;

impl Function for IsErr {
    fn call(&mut self, args: &[Any]) -> Any {
        let v = args[0].kind() == Kind::Error;
        Const::new_bool(v, args[0].len()).into()
    }
}

/// Go's `Ok`: an error becomes none.
pub struct Ok {
    defuse: SuperDefuse,
}

impl Ok {
    fn new(rctx: &Arc<Context>) -> Ok {
        Ok {
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Function for Ok {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = self.defuse.eval(&args[0]);
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                if vec.kind() == Kind::Error {
                    return NoneVec::new(vec.len()).into();
                }
                vec.clone()
            },
            vec![vec],
        )
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Some`: a value becomes an option's some.
pub struct Some_ {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
}

impl Some_ {
    fn new(rctx: &Arc<Context>) -> Some_ {
        Some_ {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
        }
    }
}

impl Function for Some_ {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = self.defuse.eval(&args[0]);
        let sctx = &self.rctx.sctx;
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                match vec.kind() {
                    Kind::Error | Kind::Option | Kind::Missing => vec.clone(),
                    Kind::None => {
                        ErrorVec::new_string(sctx, "none cannot be some", vec.len()).into()
                    }
                    _ => {
                        OptionVec::new_some(sctx.lookup_type_option(&vec.typ()), vec.clone()).into()
                    }
                }
            },
            vec![vec],
        )
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}
