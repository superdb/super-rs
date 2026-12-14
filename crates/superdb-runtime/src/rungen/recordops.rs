//! rungen for the record-shaping operators put, drop and rename (the
//! vector half of Go's `compileVam` cases for them in
//! `compiler/rungen/vop.go`, with `compileVamRecordExprOf` from
//! `vexpr.go`, `compileLval` from `expr.go`, and
//! `dag.NewRecordExprFromAssignments`).
//!
//! Cut needs nothing here: the semantic pass turns it into a values
//! operator with a record expression.

use superdb_dag as dag;

use super::Builder;
use crate::error::{Error, Result};
use crate::expr::dropper::Dropper;
use crate::expr::lval::{Lval, LvalElem};
use crate::expr::putter::Putter;
use crate::expr::recordexpr::{RecordElem, RecordExpr};
use crate::expr::renamer::Renamer;
use crate::expr::{BoxEval, Grow};
use crate::op::Values;
use crate::vio::BoxPuller;

impl Builder {
    /// Go's `PutOp` case: `put a:=x, b.c:=y` becomes `values {...this,
    /// a:x, b:{...this.b, c:y}}` with put's record expressions, wrapped in
    /// a [`Putter`].
    pub(super) fn compile_put(&mut self, o: &dag::PutOp, parent: BoxPuller) -> Result<BoxPuller> {
        let mut rec = record_expr_from_assignments(&o.args)?;
        merge_record_expr_with_chain(&mut rec, &[]);
        let e = self.compile_record_expr_of(&rec, true)?;
        let putter: BoxEval = Box::new(Putter::new(&self.rctx, e));
        Ok(Box::new(Values::new(parent, vec![putter])))
    }

    /// Go's `DropOp` case.
    pub(super) fn compile_drop(&mut self, o: &dag::DropOp, parent: BoxPuller) -> Result<BoxPuller> {
        let fields = o
            .args
            .iter()
            .map(|e| match e {
                dag::Expr::ThisExpr(t) => Ok(t.chain.iter().map(|e| e.id.clone()).collect()),
                // Go asserts this and panics otherwise.
                _ => Err(Error::new(
                    "internal error: drop of a field that isn't a path",
                )),
            })
            .collect::<Result<Vec<Vec<String>>>>()?;
        let dropper: BoxEval = Box::new(Dropper::new(&self.rctx, &fields));
        Ok(Box::new(Values::new(parent, vec![dropper])))
    }

    /// Go's `RenameOp` case, with `compileAssignmentsToLvals`.
    pub(super) fn compile_rename(
        &mut self,
        o: &dag::RenameOp,
        parent: BoxPuller,
    ) -> Result<BoxPuller> {
        let mut srcs = Vec::with_capacity(o.args.len());
        let mut dsts = Vec::with_capacity(o.args.len());
        for a in &o.args {
            srcs.push(self.compile_lval(&a.rhs)?);
            dsts.push(self.compile_lval(&a.lhs)?);
        }
        let renamer: BoxEval = Box::new(Renamer::new(&self.rctx, srcs, dsts));
        Ok(Box::new(Values::new(parent, vec![renamer])))
    }

    /// Go's `compileLval`.  An index (as in `this[x]`) is compiled as a
    /// vector expression here; Go compiles it as a sam expression.
    fn compile_lval(&mut self, e: &Option<dag::Expr>) -> Result<Lval> {
        superdb_vector::stack::grow(|| match e {
            Some(dag::Expr::DotExpr(d)) => {
                let mut lhs = self.compile_lval(&d.lhs)?;
                lhs.elems.push(LvalElem::Static(d.rhs.clone()));
                Ok(lhs)
            }
            Some(dag::Expr::IndexExpr(i)) => {
                let mut container = self.compile_lval(&i.expr)?;
                let index = self.compile_expr_opt(&i.index)?;
                container.elems.push(LvalElem::Expr(index));
                Ok(container)
            }
            Some(dag::Expr::ThisExpr(t)) => Ok(Lval::new(
                t.chain
                    .iter()
                    .map(|e| LvalElem::Static(e.id.clone()))
                    .collect(),
            )),
            e => Err(Error::new(format!("internal error: invalid lval {e:?}"))),
        })
    }

    /// Go's `compileVamRecordExprOf`: compiles `e` and, if `put` is true,
    /// compiles it and the record expressions nested in its fields as the
    /// put operator's record expressions (see
    /// [`merge_record_expr_with_chain`] and [`RecordExpr::new_put`]).
    pub(super) fn compile_record_expr_of(
        &mut self,
        e: &dag::RecordExpr,
        put: bool,
    ) -> Result<BoxEval> {
        let mut elems = Vec::with_capacity(e.elems.len());
        for elem in &e.elems {
            match elem {
                dag::RecordElem::Field(f) => {
                    let e = match &f.value {
                        // A nested record expression's evaluator recurses
                        // in evaluation and drop, so it grows the stack
                        // as compile_expr's evaluators do.
                        Some(dag::Expr::RecordExpr(rec)) if put => {
                            Grow::boxed(superdb_vector::stack::grow(|| {
                                self.compile_record_expr_of(rec, true)
                            })?)
                        }
                        value => self.compile_expr_opt(value)?,
                    };
                    elems.push(RecordElem::Field(f.name.clone(), e));
                }
                dag::RecordElem::Spread(s) => {
                    let e = self.compile_expr_opt(&s.expr)?;
                    elems.push(RecordElem::Spread(e));
                }
            }
        }
        Ok(Box::new(if put {
            RecordExpr::new_put(&self.rctx, elems)
        } else {
            RecordExpr::new(&self.rctx, elems)
        }))
    }
}

/// Go's `dag.NewRecordExprFromAssignments`: a record expression whose
/// fields are the static paths on the left of `assignments`, nested as
/// needed, with the expressions on the right as their values.
fn record_expr_from_assignments(assignments: &[dag::Assignment]) -> Result<dag::RecordExpr> {
    let mut rec = dag::RecordExpr { elems: Vec::new() };
    for a in assignments {
        let Some(dag::Expr::ThisExpr(lhs)) = &a.lhs else {
            return Err(Error::new(format!(
                "dynamic field name not supported: {:?}",
                a.lhs
            )));
        };
        let path: Vec<String> = lhs.chain.iter().map(|e| e.id.clone()).collect();
        if path.is_empty() {
            // The semantic pass rejects an assignment to this.
            return Err(Error::new("internal error: assignment to this"));
        }
        add_path_to_record_expr(&mut rec, &path, a.rhs.clone());
    }
    Ok(rec)
}

/// Go's `addChainToRecordExpr`: adds a field at `path` with the value
/// `expr` to `rec`, adding record expressions for the path's other names
/// where `rec` lacks them.
fn add_path_to_record_expr(rec: &mut dag::RecordExpr, path: &[String], expr: Option<dag::Expr>) {
    // Paths are as long as the parser allows.
    superdb_vector::stack::grow(|| add_path_here(rec, path, expr))
}

fn add_path_here(rec: &mut dag::RecordExpr, path: &[String], expr: Option<dag::Expr>) {
    if path.len() == 1 {
        rec.elems.push(dag::RecordElem::Field(Box::new(dag::Field {
            name: path[0].clone(),
            value: expr,
        })));
        return;
    }
    let i = rec
        .elems
        .iter()
        .position(|elem| matches!(elem, dag::RecordElem::Field(f) if f.name == path[0]));
    let i = i.unwrap_or_else(|| {
        rec.elems.push(dag::RecordElem::Field(Box::new(dag::Field {
            name: path[0].clone(),
            value: Some(dag::Expr::RecordExpr(Box::new(dag::RecordExpr {
                elems: Vec::new(),
            }))),
        })));
        rec.elems.len() - 1
    });
    // The semantic pass rejects assigning to both a path and a path under
    // it (e.g., `a:=1, a.b:=2`), so this field's value is a record
    // expression this function added.  Go panics if it isn't.
    let dag::RecordElem::Field(f) = &mut rec.elems[i] else {
        unreachable!("position found a field");
    };
    match &mut f.value {
        Some(dag::Expr::RecordExpr(child)) => add_path_to_record_expr(child, &path[1..], expr),
        _ => panic!(
            "internal error: put of {} into a field that isn't a record expression",
            path.join(".")
        ),
    }
}

/// Go's `mergeRecordExprWithChain`: makes `rec`, the record expression of
/// a put into the value at `chain`, start by spreading that value, and
/// does the same for the record expressions nested in its fields, so each
/// record keeps the fields it has and gets the fields of the put.
fn merge_record_expr_with_chain(rec: &mut dag::RecordExpr, chain: &[String]) {
    let this = dag::Expr::ThisExpr(Box::new(dag::ThisExpr {
        chain: chain
            .iter()
            .map(|id| dag::ChainElem {
                id: id.clone(),
                noneish: false,
                nullish: false,
            })
            .collect(),
    }));
    rec.elems.insert(
        0,
        dag::RecordElem::Spread(Box::new(dag::Spread { expr: Some(this) })),
    );
    for elem in &mut rec.elems {
        if let dag::RecordElem::Field(f) = elem
            && let Some(dag::Expr::RecordExpr(child)) = &mut f.value
        {
            let mut chain = chain.to_vec();
            chain.push(f.name.clone());
            superdb_vector::stack::grow(|| merge_record_expr_with_chain(child, &chain));
        }
    }
}
