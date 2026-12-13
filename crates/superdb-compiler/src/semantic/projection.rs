//! Rewriting expressions in terms of an aggregation's groupings.
//!
//! Go: `compiler/semantic/projection.go`.

use super::Translator;
use super::compare::eq_expr;
use super::scope::quote;
use super::sem::{self, Expr};
use super::sql::{ExprLoc, agg_tmp, group_tmp};

pub fn replace_groupings(t: &mut Translator, input: Expr, groupings: &[ExprLoc]) -> (Expr, bool) {
    let mut ok = true;
    let mut errs = Vec::new();
    let out = expr_walk(input, &mut |e: Expr| {
        if let Some(i) = expr_match(&e, groupings) {
            return (
                sem::new_this(e.node(), sem::new_chain(&["g".to_string(), group_tmp(i)])),
                true,
            );
        }
        match e {
            Expr::This(this) => {
                if let Some(first) = this.chain.first() {
                    // Go panics on a first element other than in, out, or g,
                    // which can't happen in a select scope.
                    if first.id == "in" {
                        ok = false;
                        let last = &this.chain[this.chain.len() - 1].id;
                        errs.push((
                            this.node,
                            format!("column {} must appear in GROUP BY clause", quote(last)),
                        ));
                        return (Expr::This(this), true);
                    }
                }
                (Expr::This(this), false)
            }
            Expr::AggRef(r) => (
                sem::new_this(r.node, sem::new_chain(&["g".to_string(), agg_tmp(r.index)])),
                false,
            ),
            // Go panics on an AggFunc since all of them should have been
            // turned into AggRefs before this is called.
            e => (e, false),
        }
    });
    for (loc, err) in errs {
        t.error(loc, err);
    }
    (out, ok)
}

pub fn expr_match(target: &Expr, exprs: &[ExprLoc]) -> Option<usize> {
    exprs.iter().position(|e| eq_expr(target, &e.expr))
}

pub type ExprVisitor<'a> = dyn FnMut(Expr) -> (Expr, bool) + 'a;

fn walk_opt(e: Option<sem::BExpr>, visit: &mut ExprVisitor) -> Option<sem::BExpr> {
    e.map(|e| Box::new(expr_walk(*e, visit)))
}

fn walk_box(mut e: sem::BExpr, visit: &mut ExprVisitor) -> sem::BExpr {
    let inner = std::mem::replace(&mut *e, Expr::bad());
    *e = expr_walk(inner, visit);
    e
}

pub fn expr_walk(e: Expr, visit: &mut ExprVisitor) -> Expr {
    super::grow(|| expr_walk_inner(e, visit))
}

fn expr_walk_inner(e: Expr, visit: &mut ExprVisitor) -> Expr {
    let (e, stop) = visit(e);
    if stop {
        return e;
    }
    match e {
        Expr::AggFunc(mut e) => {
            e.expr = walk_opt(e.expr, visit);
            e.params = e.params.into_iter().map(|p| expr_walk(p, visit)).collect();
            e.filter = walk_opt(e.filter, visit);
            Expr::AggFunc(e)
        }
        Expr::Array(mut e) => {
            e.elems = walk_array_elems(e.elems, visit);
            Expr::Array(e)
        }
        Expr::Binary(mut e) => {
            e.lhs = walk_box(e.lhs, visit);
            e.rhs = walk_box(e.rhs, visit);
            Expr::Binary(e)
        }
        Expr::Call(mut e) => {
            e.args = e.args.into_iter().map(|a| expr_walk(a, visit)).collect();
            Expr::Call(e)
        }
        Expr::Cond(mut e) => {
            e.cond = walk_box(e.cond, visit);
            e.then = walk_box(e.then, visit);
            e.else_ = walk_opt(e.else_, visit);
            Expr::Cond(e)
        }
        Expr::Dot(mut e) => {
            e.lhs = walk_box(e.lhs, visit);
            Expr::Dot(e)
        }
        Expr::Index(mut e) => {
            e.expr = walk_box(e.expr, visit);
            e.index = walk_box(e.index, visit);
            Expr::Index(e)
        }
        Expr::IsNull(mut e) => {
            e.expr = walk_box(e.expr, visit);
            Expr::IsNull(e)
        }
        Expr::TypeAssert(mut e) => {
            e.expr = walk_box(e.expr, visit);
            e.typ = walk_box(e.typ, visit);
            Expr::TypeAssert(e)
        }
        Expr::Match(mut e) => {
            e.expr = walk_box(e.expr, visit);
            e.cases = e
                .cases
                .into_iter()
                .map(|c| sem::MatchCase {
                    typ: expr_walk(c.typ, visit),
                    input: expr_walk(c.input, visit),
                    expr: expr_walk(c.expr, visit),
                })
                .collect();
            e.else_input = walk_opt(e.else_input, visit);
            e.else_ = walk_opt(e.else_, visit);
            Expr::Match(e)
        }
        Expr::MapCall(mut e) => {
            e.expr = walk_box(e.expr, visit);
            Expr::MapCall(e)
        }
        Expr::Map(mut e) => {
            e.entries = e
                .entries
                .into_iter()
                .map(|ent| sem::Entry {
                    key: expr_walk(ent.key, visit),
                    value: expr_walk(ent.value, visit),
                })
                .collect();
            Expr::Map(e)
        }
        Expr::Record(mut e) => {
            e.elems = e
                .elems
                .into_iter()
                .map(|elem| match elem {
                    sem::RecordElem::Field(f) => sem::RecordElem::Field(sem::FieldElem {
                        node: f.node,
                        name: f.name,
                        value: expr_walk(f.value, visit),
                    }),
                    sem::RecordElem::Spread(s) => sem::RecordElem::Spread(sem::SpreadElem {
                        node: s.node,
                        expr: expr_walk(s.expr, visit),
                    }),
                })
                .collect();
            Expr::Record(e)
        }
        Expr::RegexpMatch(mut e) => {
            e.expr = walk_box(e.expr, visit);
            Expr::RegexpMatch(e)
        }
        Expr::RegexpSearch(mut e) => {
            e.expr = walk_box(e.expr, visit);
            Expr::RegexpSearch(e)
        }
        Expr::SearchTerm(mut e) => {
            e.expr = walk_box(e.expr, visit);
            Expr::SearchTerm(e)
        }
        Expr::Set(mut e) => {
            e.elems = walk_array_elems(e.elems, visit);
            Expr::Set(e)
        }
        Expr::Slice(mut e) => {
            e.expr = walk_box(e.expr, visit);
            e.from = walk_opt(e.from, visit);
            e.to = walk_opt(e.to, visit);
            Expr::Slice(e)
        }
        Expr::Unary(mut e) => {
            e.operand = walk_box(e.operand, visit);
            Expr::Unary(e)
        }
        // Go doesn't traverse a subquery ("XXX This might need to be
        // traversed?").
        e @ (Expr::AggRef(_)
        | Expr::Bad(_)
        | Expr::FuncRef(_)
        | Expr::Primitive(_)
        | Expr::Subquery(_)
        | Expr::This(_)
        | Expr::Type(_)) => e,
    }
}

fn walk_array_elems(elems: Vec<sem::ArrayElem>, visit: &mut ExprVisitor) -> Vec<sem::ArrayElem> {
    elems
        .into_iter()
        .map(|elem| match elem {
            sem::ArrayElem::Spread(s) => sem::ArrayElem::Spread(sem::SpreadElem {
                node: s.node,
                expr: expr_walk(s.expr, visit),
            }),
            sem::ArrayElem::Expr(x) => sem::ArrayElem::Expr(sem::ExprElem {
                node: x.node,
                expr: expr_walk(x.expr, visit),
            }),
        })
        .collect()
}

/// Calls `visit` on each `this` expression in `e`.
pub fn walk_this(e: &Expr, visit: &mut dyn FnMut(&sem::ThisExpr)) {
    expr_walk(e.clone(), &mut |e| {
        if let Expr::This(this) = &e {
            visit(this);
        }
        (e, false)
    });
}
