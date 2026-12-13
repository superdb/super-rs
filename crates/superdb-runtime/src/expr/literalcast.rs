//! Casts to a literal type or type name (Go's `runtime/expr/cast.go`).

use std::sync::Arc;

use superdb::{Type, Value};
use superdb_vector::{APPLY_RIP_UNIONS, Any, Error as ErrorVec, Kind, Named, under};

use super::cast::{cast, has_ref, to};
use super::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::context::Context;

/// Go's `NewLiteralCast`: a cast of `expr` to the type (or type name)
/// `typ`, the value of a literal.  Gives `expr` back if `typ` isn't one
/// (or is one this runtime can't cast to yet), so that the cast is
/// compiled as a call of the cast function.
pub fn new_literal_cast(
    rctx: &Arc<Context>,
    expr: BoxEval,
    typ: &Value,
) -> std::result::Result<BoxEval, BoxEval> {
    let sctx = &rctx.sctx;
    match typ {
        Value::Type(t) => {
            let Ok(t) = sctx.translate_type(t) else {
                return Err(expr);
            };
            if has_ref(&t) {
                return Err(expr);
            }
            // Casting to any yields super(all) values.
            let typ = sctx.any_to_super(&t);
            let complex = typ.id() >= superdb::FIRST_COMPLEX_ID;
            Ok(Box::new(Caster {
                rctx: rctx.clone(),
                defuse: SuperDefuse::new(rctx),
                expr,
                target: if complex {
                    Target::Complex(typ)
                } else {
                    Target::Primitive(typ)
                },
            }))
        }
        Value::String(name) => {
            if superdb::Context::new()
                .lookup_type_named(name, &Type::NULL)
                .is_err()
            {
                return Err(expr);
            }
            Ok(Box::new(Caster {
                rctx: rctx.clone(),
                defuse: SuperDefuse::new(rctx),
                expr,
                target: Target::Named(name.clone()),
            }))
        }
        _ => Err(expr),
    }
}

/// The target of a [`Caster`].
enum Target {
    /// Go's `casterPrimitive`: a type whose ID is a primitive type's
    /// (including a named type of one).
    Primitive(Type),
    /// Go's `casterComplex`.
    Complex(Type),
    /// Go's `casterNamedType`: a named type with the underlying type of
    /// each value.
    Named(String),
}

/// Go's `casterPrimitive`, `casterComplex` and `casterNamedType`.
struct Caster {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    expr: BoxEval,
    target: Target,
}

impl Evaluator for Caster {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.defuse.eval(&self.expr.eval(this));
        let rctx = &self.rctx;
        let target = &self.target;
        apply_all(
            APPLY_RIP_UNIONS,
            |vecs| {
                let vec = &vecs[0];
                match target {
                    Target::Primitive(typ) => to(rctx, vec, typ),
                    Target::Complex(typ) => {
                        if vec.kind() == Kind::Error {
                            return vec.clone();
                        }
                        cast(rctx, vec, typ)
                    }
                    Target::Named(name) => cast_to_named(rctx, vec, name),
                }
            },
            vec![vec],
        )
    }
}

/// Go's `CastToNamed`: casts `vec`, whose values are of a single type, to
/// the named type `name` with `vec`'s underlying type.
pub fn cast_to_named(rctx: &Context, vec: &Any, name: &str) -> Any {
    let sctx = &rctx.sctx;
    if vec.kind() == Kind::Error {
        return vec.clone();
    }
    let vec = under(vec);
    match sctx.lookup_type_named(name, &vec.typ()) {
        Ok(named) => Named::new(named, vec.clone()).into(),
        Err(err) => ErrorVec::new_string(sctx, &err.to_string(), vec.len()).into(),
    }
}
