//! User-defined functions (Go's `runtime/expr/udf.go`).

use std::sync::Arc;

use superdb::Field;
use superdb_vector::{Any, Error as ErrorVec, Null, Record};

use super::BoxEval;
use super::function::Function;
use crate::context::Context;
use crate::error::Result;

/// The deepest a user-defined function may recurse (Go's
/// `MaxStackDepth`).  A call nested deeper returns an error value.
pub const MAX_STACK_DEPTH: usize = 10_000;

/// Compiles a function's body.  rungen hands one to a [`Udf`] whose body
/// is compiled when it's first called (see [`Udf::lazy`]).
pub type CompileBody = Box<dyn FnOnce() -> Result<BoxEval> + Send>;

/// A user-defined function, as the [`Function`] of a
/// [`Call`](super::call::Call) (Go's `UDF`).  A call evaluates the body on
/// a record of the arguments, whose fields are named for the parameters.
///
/// Go compiles a function's body once per call site and lets a recursive
/// call re-enter the body it's in, counting how deeply it's nested.  An
/// evaluator here takes `&mut self` and so can't be re-entered: instead a
/// recursive call has its own copy of the body, compiled when it's first
/// called, so a recursion `n` deep compiles `n` copies.  Each copy knows
/// its depth, which is the number of calls of the function Go would have
/// open when it runs, so the depth limit holds as Go's does.
pub struct Udf {
    rctx: Arc<Context>,
    name: String,
    params: Vec<String>,
    depth: usize,
    body: Body,
}

/// A function's body, compiled or not yet.
enum Body {
    Compiled(BoxEval),
    Lazy(CompileBody),
    /// The compile failed (it can't for a body that compiled once
    /// already, but if it did, each call returns this error).
    Failed(String),
    /// A placeholder while a lazy body compiles.
    Compiling,
}

impl Udf {
    /// A function with a compiled body (Go's `NewUDF` and setting its
    /// `Body`).  `depth` is 1 plus the number of calls of the function
    /// that are open whenever this one runs.
    pub fn new(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        body: BoxEval,
    ) -> Udf {
        Udf::with_body(rctx, name, params, depth, Body::Compiled(body))
    }

    /// A function whose body `compile` compiles when it's first called,
    /// for a recursive call.  A call deeper than [`MAX_STACK_DEPTH`]
    /// never compiles it.
    pub fn lazy(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        compile: CompileBody,
    ) -> Udf {
        Udf::with_body(rctx, name, params, depth, Body::Lazy(compile))
    }

    fn with_body(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        body: Body,
    ) -> Udf {
        Udf {
            rctx: rctx.clone(),
            name: name.to_string(),
            params: params.to_vec(),
            depth,
            body,
        }
    }

    /// The body, compiling it first if it's lazy, or the compile's error.
    fn body(&mut self) -> std::result::Result<&mut BoxEval, String> {
        if let Body::Lazy(_) = self.body {
            let Body::Lazy(compile) = std::mem::replace(&mut self.body, Body::Compiling) else {
                unreachable!()
            };
            self.body = match compile() {
                Ok(e) => Body::Compiled(e),
                Err(err) => Body::Failed(err.message().to_string()),
            };
        }
        match &mut self.body {
            Body::Compiled(e) => Ok(e),
            Body::Failed(msg) => Err(msg.clone()),
            Body::Lazy(_) | Body::Compiling => unreachable!("body compiled above"),
        }
    }
}

impl Function for Udf {
    fn call(&mut self, args: &[Any]) -> Any {
        let n = args[0].len();
        let sctx = &self.rctx.sctx;
        if self.depth > MAX_STACK_DEPTH {
            let msg = format!("stack overflow in function {:?}", self.name);
            return ErrorVec::new_string(sctx, &msg, n).into();
        }
        // With no parameters, the call's only argument is `this`, which
        // gives the length.
        let this: Any = if self.params.is_empty() {
            Null::new(n).into()
        } else {
            let fields = self
                .params
                .iter()
                .zip(args)
                .map(|(p, arg)| Field::new(p.clone(), arg.typ()))
                .collect();
            let typ = sctx.must_lookup_type_record(fields);
            Record::new(typ, args.to_vec(), n).into()
        };
        let sctx = sctx.clone();
        match self.body() {
            Ok(body) => body.eval(&this),
            Err(msg) => ErrorVec::new_string(&sctx, &msg, n).into(),
        }
    }
}
