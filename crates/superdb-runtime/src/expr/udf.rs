//! User-defined functions (Go's `runtime/expr/udf.go`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use superdb::Field;
use superdb_vector::{Any, Error as ErrorVec, Null, Record};

use super::BoxEval;
use super::function::Function;
use crate::context::Context;
use crate::error::Result;

/// The deepest a user-defined function may recurse (Go's
/// `MaxStackDepth`).  A call nested deeper returns an error value.
pub const MAX_STACK_DEPTH: usize = 10_000;

/// Compiles a copy of a function's body, for a [`Udf`] that compiles
/// its body when it's called (see [`Udf::pooled`]).
pub type CompileBody = Box<dyn FnMut() -> Result<BoxEval> + Send>;

/// The compiled bodies of a query's recursive calls that aren't running,
/// by key (see [`Udf::pooled`]).
#[derive(Default)]
pub struct BodyPool {
    idle: Mutex<HashMap<String, Vec<BoxEval>>>,
}

impl BodyPool {
    /// Takes an idle body for `key`, if there is one.
    fn checkout(&self, key: &str) -> Option<BoxEval> {
        self.lock().get_mut(key).and_then(Vec::pop)
    }

    /// Returns `body`, a body for `key`, to the pool.
    fn checkin(&self, key: &str, body: BoxEval) {
        self.lock().entry(key.to_string()).or_default().push(body);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<BoxEval>>> {
        // A panic while the lock is held is a bug that has already ended
        // the query, so a poisoned lock is taken as is.
        self.idle.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A user-defined function, as the [`Function`] of a
/// [`Call`](super::call::Call) (Go's `UDF`).  A call evaluates the body on
/// a record of the arguments, whose fields are named for the parameters.
///
/// Go compiles a function's body once per call site and lets a recursive
/// call re-enter the body it's in, counting how deeply it's nested.  An
/// evaluator here takes `&mut self` and so can't be re-entered: instead a
/// recursive call runs a copy of the body for its depth, taken from the
/// query's [`BodyPool`] and returned when the call is done.  Each copy
/// knows its depth, which is the number of calls of the function Go would
/// have open when it runs, so the depth limit holds as Go's does.  The
/// calls at one depth run one after another, so they share a copy: the
/// copies grow with the depth of the recursion, not with its number of
/// calls.
pub struct Udf {
    rctx: Arc<Context>,
    name: String,
    params: Vec<String>,
    depth: usize,
    body: Body,
    /// Keeps the query's pool alive (see [`Udf::new`]).
    _pool: Option<Arc<BodyPool>>,
}

/// A function's body: compiled, or a copy from a pool.
enum Body {
    Compiled(BoxEval),
    Pooled {
        pool: Weak<BodyPool>,
        key: String,
        compile: CompileBody,
    },
}

impl Udf {
    /// A function with a compiled body (Go's `NewUDF` and setting its
    /// `Body`).  `depth` is 1 plus the number of calls of the function
    /// that are open whenever this one runs.  The functions rungen builds
    /// before the query runs hold the query's `pool`, which the bodies in
    /// the pool refer to only weakly, so the pool and its bodies are
    /// freed with the query.
    pub fn new(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        body: BoxEval,
        pool: Option<Arc<BodyPool>>,
    ) -> Udf {
        Udf::with_body(rctx, name, params, depth, Body::Compiled(body), pool)
    }

    /// A recursive call, whose body is a copy from `pool` under `key`, or
    /// a new copy from `compile` if no copy is idle.  `key` names the
    /// function and the depth of each function whose calls are open when
    /// this one runs, so copies with the same key are the same.  A call
    /// deeper than [`MAX_STACK_DEPTH`] never compiles one.
    pub fn pooled(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        pool: Weak<BodyPool>,
        key: String,
        compile: CompileBody,
    ) -> Udf {
        let body = Body::Pooled { pool, key, compile };
        Udf::with_body(rctx, name, params, depth, body, None)
    }

    fn with_body(
        rctx: &Arc<Context>,
        name: &str,
        params: &[String],
        depth: usize,
        body: Body,
        pool: Option<Arc<BodyPool>>,
    ) -> Udf {
        Udf {
            rctx: rctx.clone(),
            name: name.to_string(),
            params: params.to_vec(),
            depth,
            body,
            _pool: pool,
        }
    }

    /// Evaluates the body on `this`.
    fn eval_body(&mut self, this: &Any) -> Any {
        match &mut self.body {
            Body::Compiled(e) => e.eval(this),
            Body::Pooled { pool, key, compile } => {
                let pool = pool.upgrade();
                let mut body = match pool.as_ref().and_then(|p| p.checkout(key)) {
                    Some(body) => body,
                    None => match compile() {
                        Ok(body) => {
                            self.rctx.count_udf_body();
                            body
                        }
                        // It compiled once already, so it can't fail, but
                        // if it did, the call returns its error.
                        Err(err) => {
                            return ErrorVec::new_string(
                                &self.rctx.sctx,
                                err.message(),
                                this.len(),
                            )
                            .into();
                        }
                    },
                };
                let out = body.eval(this);
                if let Some(pool) = pool {
                    pool.checkin(key, body);
                }
                out
            }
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
        self.eval_body(&this)
    }
}
