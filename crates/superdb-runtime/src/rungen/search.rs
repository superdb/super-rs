//! rungen for search and pattern-matching expressions (Go's
//! `compileVamRegexpMatch`, `compileVamStringMatch`,
//! `compileVamRegexpSearch`, `compileVamSearch` and
//! `compileVamMatchExpr` in `compiler/rungen/vexpr.go`, with the type
//! assertions that a match expression's cases use).

use superdb::{Type, Value};
use superdb_dag as dag;
use superdb_regexp::{Regexp, SyntaxError};

use super::Builder;
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::expr::matchexpr::{Match, MatchCase};
use crate::expr::search::{
    ContainsFoldMatcher, LiteralMatcher, LiteralOp, RegexpMatcher, Search, StringMatch,
};
use crate::search::SearchExpr;

/// Go's `CompileRegexp` (in `runtime/sam/expr/boolean.go`): compiles
/// `pattern`, giving an error that quotes the whole pattern.
fn compile_regexp(pattern: &str) -> Result<Regexp> {
    Regexp::compile(pattern)
        .map_err(|err| Error::new(SyntaxError::new(err.code, pattern).to_string()))
}

impl Builder {
    /// Go's `compileVamRegexpMatch`.
    pub(super) fn compile_regexp_match(&mut self, e: &dag::RegexpMatchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let re = compile_regexp(&e.pattern)?;
        Ok(Box::new(StringMatch::new(
            self.sctx(),
            "regexp",
            Box::new(RegexpMatcher(re)),
            operand,
        )))
    }

    /// Go's `compileVamStringMatch`.
    pub(super) fn compile_string_match(&mut self, e: &dag::StringMatchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let op = match e.op.as_str() {
            "equal" => LiteralOp::Equal,
            "prefix" => LiteralOp::Prefix,
            "suffix" => LiteralOp::Suffix,
            "contains" => LiteralOp::Contains,
            op => {
                return Err(Error::new(format!("unknown string match operation {op:?}")));
            }
        };
        // StringMatchExpr comes from a RegexpMatchExpr, so it reports
        // errors the same way.
        Ok(Box::new(StringMatch::new(
            self.sctx(),
            "regexp",
            Box::new(LiteralMatcher::new(op, &e.literal)),
            operand,
        )))
    }

    /// Go's `compileVamRegexpSearch`.
    pub(super) fn compile_regexp_search(&mut self, e: &dag::RegexpSearchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let re = compile_regexp(&e.pattern)?;
        Ok(Box::new(Search::new(
            self.sctx(),
            Box::new(RegexpMatcher(re)),
            operand,
        )))
    }

    /// Go's `compileVamSearch`.
    pub(super) fn compile_search(&mut self, e: &dag::SearchExpr) -> Result<BoxEval> {
        let val = superdb::sup::parse_value(self.sctx(), &e.value)?;
        let operand = self.compile_expr_opt(&e.expr)?;
        if val.typ(self.sctx()).under() == &Type::STRING {
            // Do a grep-style substring search instead of an exact match
            // on each value.
            let term = superdb::nfc(under_string(&val));
            return Ok(Box::new(Search::new(
                self.sctx(),
                Box::new(ContainsFoldMatcher::new(&term)),
                operand,
            )));
        }
        Ok(Box::new(Search::new_term(
            &self.rctx, &e.text, val, operand,
        )))
    }

    /// Go's `compileVamMatchExpr`.
    pub(super) fn compile_match_expr(&mut self, e: &dag::MatchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let mut cases = Vec::new();
        for c in &e.cases {
            let typ = self.compile_expr_opt(&c.r#type)?;
            let input = self.compile_expr_opt(&c.input)?;
            let expr = self.compile_expr_opt(&c.expr)?;
            cases.push(MatchCase { typ, input, expr });
        }
        let r#else = match &e.r#else {
            Some(else_expr) => {
                let input = self.compile_expr_opt(&e.else_input)?;
                let expr = self.compile_expr(else_expr)?;
                Some((expr, input))
            }
            None => None,
        };
        Ok(Box::new(Match::new(&self.rctx, operand, cases, r#else)))
    }
}

/// Go's `CompileSearch`: a search expression that's true of the strings
/// of a BSUP column frame if any value of the frame might match `e` (it
/// may also be true of frames with no match), or `None` if there's no
/// useful one.
pub fn compile_search(sctx: &superdb::Context, e: &dag::Expr) -> Result<Option<SearchExpr>> {
    match e {
        dag::Expr::BinaryExpr(e) => {
            if let Some(literal) = field_equal_or_in(sctx, e)? {
                return Ok(search_for_literal(sctx, &literal));
            }
            let (Some(lhs), Some(rhs)) = (&e.lhs, &e.rhs) else {
                return Ok(None);
            };
            match e.op.as_str() {
                "and" => {
                    let left = compile_search(sctx, lhs)?;
                    let right = compile_search(sctx, rhs)?;
                    Ok(match (left, right) {
                        (None, right) => right,
                        (left, None) => left,
                        (Some(l), Some(r)) => Some(SearchExpr::and(l, r)),
                    })
                }
                "or" => {
                    let left = compile_search(sctx, lhs)?;
                    let right = compile_search(sctx, rhs)?;
                    Ok(match (left, right) {
                        (Some(l), Some(r)) => Some(SearchExpr::or(l, r)),
                        _ => None,
                    })
                }
                _ => Ok(None),
            }
        }
        dag::Expr::SearchExpr(e) => {
            let literal = superdb::sup::parse_value(sctx, &e.value)?;
            if literal.typ(sctx).under() != &Type::STRING {
                return Ok(None);
            }
            let pattern = superdb::nfc(under_string(&literal));
            Ok(SearchExpr::for_string_case(pattern.as_bytes()))
        }
        dag::Expr::RegexpSearchExpr(e) => {
            if !matches!(e.expr, Some(dag::Expr::ThisExpr(_))) {
                return Ok(None);
            }
            let Some((literal, fold)) = superdb_regexp::syntax::parse_literal(&e.pattern) else {
                return Ok(None);
            };
            if !fold {
                return Ok(SearchExpr::for_string(literal.as_bytes()));
            }
            let expr = SearchExpr::for_string_case(literal.as_bytes());
            let odd = odd_fold_variants(&literal);
            Ok(match expr {
                Some(expr) if !odd.is_empty() => {
                    Some(SearchExpr::or(expr, SearchExpr::for_any_string(&odd)))
                }
                expr => expr,
            })
        }
        _ => Ok(None),
    }
}

/// Go's `isFieldEqualOrIn`: the literal of `this == literal` or
/// `literal in this`, where `this` is any path (Go checks only that the
/// operand is a `ThisExpr`).
fn field_equal_or_in(sctx: &superdb::Context, e: &dag::BinaryExpr) -> Result<Option<Value>> {
    let literal = match (e.op.as_str(), &e.lhs, &e.rhs) {
        ("==", Some(dag::Expr::ThisExpr(_)), Some(dag::Expr::PrimitiveExpr(p))) => p,
        ("in", Some(dag::Expr::PrimitiveExpr(p)), Some(dag::Expr::ThisExpr(_))) => p,
        _ => return Ok(None),
    };
    Ok(Some(superdb::sup::parse_value(sctx, &literal.value)?))
}

/// Go's `newSearchForLiteral`.  A BSUP frame's search scans only its
/// strings, so it can't rule out other values (e.g., IP addresses).
fn search_for_literal(sctx: &superdb::Context, val: &Value) -> Option<SearchExpr> {
    if val.typ(sctx).under() != &Type::STRING {
        return None;
    }
    SearchExpr::for_string(under_string(val).as_bytes())
}

/// Go's `OddFoldVariants` (in `runtime/sam/expr/filter.go`): the case
/// variants of the letters in `literal` whose UTF-8 encodings have a
/// different length (e.g., the Kelvin sign for k), which an ASCII
/// case-insensitive search doesn't match.
fn odd_fold_variants(literal: &str) -> Vec<String> {
    use superdb_regexp::unicode::simple_fold;
    let len = |r: u32| char::from_u32(r).map_or(3, char::len_utf8);
    let mut odd: Vec<String> = Vec::new();
    for c in literal.chars() {
        let r = u32::from(c);
        let mut f = simple_fold(r);
        while f != r {
            if len(f) != len(r) {
                let s = char::from_u32(f).map_or_else(|| "\u{fffd}".to_string(), String::from);
                if !odd.contains(&s) {
                    odd.push(s);
                }
            }
            f = simple_fold(f);
        }
    }
    odd
}

/// The string of a string value, which may be of a named type.
fn under_string(val: &Value) -> &str {
    match val {
        Value::String(s) => s,
        Value::Named(_, v) => under_string(v),
        _ => unreachable!("value of a string type isn't a string"),
    }
}
