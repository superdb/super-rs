//! Formatting AST expressions as text, for the names of derived columns.
//!
//! Go: `compiler/sfmt` (`ASTExpr` and the expression half of `canon`).  Go
//! formats the bodies of subqueries with its operator formatter, which
//! isn't ported; a subquery's body is formatted as [`UNPORTED`] here, and
//! the translator reports a name containing it as not yet supported.

use std::fmt::Write;

use crate::ast;

/// What a subquery's body is formatted as: a NUL, which a formatted name
/// can't otherwise contain (quoting escapes it).
pub const UNPORTED: &str = "\0";

/// Go's `sfmt.ASTExpr`.
pub fn ast_expr(e: &ast::Expr) -> String {
    let mut c = Canon { s: String::new() };
    c.expr(Some(e), "");
    c.s
}

struct Canon {
    s: String,
}

fn quoted_name(name: &str) -> String {
    if superdb::sup::is_identifier(name) {
        name.to_string()
    } else {
        superdb::sup::quoted_string(name)
    }
}

/// Go's `%q`.
fn go_quote(s: &str) -> String {
    super::scope::quote(s)
}

impl Canon {
    fn write(&mut self, s: &str) {
        self.s.push_str(s);
    }

    fn assignment(&mut self, lhs: Option<&ast::Expr>, rhs: &ast::Expr) {
        if let Some(lhs) = lhs {
            self.expr(Some(lhs), "");
            self.write(":=");
        }
        self.expr(Some(rhs), "");
    }

    fn assignments(&mut self, assignments: &[ast::Assignment]) {
        for (k, a) in assignments.iter().enumerate() {
            if k > 0 {
                self.write(",");
            }
            self.assignment(a.lhs.as_ref(), &a.rhs);
        }
    }

    fn exprs(&mut self, exprs: &[ast::Expr]) {
        for (k, e) in exprs.iter().enumerate() {
            if k > 0 {
                self.write(", ");
            }
            self.expr(Some(e), "");
        }
    }

    fn expr(&mut self, e: Option<&ast::Expr>, parent: &str) {
        super::grow(|| self.expr_inner(e, parent))
    }

    fn expr_inner(&mut self, e: Option<&ast::Expr>, parent: &str) {
        use ast::Expr as E;
        let Some(e) = e else {
            self.write("null");
            return;
        };
        match e {
            E::AggFuncExpr(e) => {
                let distinct = if e.distinct { "distinct " } else { "" };
                let _ = write!(self.s, "{}({distinct}", e.name);
                if let Some(x) = &e.expr {
                    self.expr(Some(x), "");
                }
                for p in &e.params {
                    self.write(", ");
                    self.expr(Some(p), "");
                }
                self.write(")");
                if let Some(f) = &e.filter {
                    self.write(" filter ");
                    self.expr(Some(f), "");
                }
            }
            E::SQLAsExpr(e) => {
                self.expr(Some(&e.expr), "");
                if let Some(label) = &e.label {
                    let _ = write!(self.s, " as {}", label.name);
                }
            }
            E::Primitive(e) => self.literal(e),
            E::IDExpr(e) => self.write(&e.id.name),
            E::DoubleQuoteExpr(e) => {
                let q = go_quote(&e.text);
                self.write(&q);
            }
            E::UnaryExpr(e) => {
                self.write(&e.op);
                self.expr(Some(&e.operand), "not");
            }
            E::BinaryExpr(e) => self.binary(e, parent),
            E::CondExpr(e) => {
                self.write("(");
                self.expr(Some(&e.cond), "");
                self.write(") ? ");
                self.expr(Some(&e.then), "");
                self.write(" : ");
                self.expr(Some(&e.else_), "");
            }
            E::CallExpr(e) => {
                self.func_ref_as_call(&e.func);
                self.write("(");
                self.exprs(&e.args);
                self.write(")");
            }
            E::CaseExpr(e) => {
                self.write("case");
                if let Some(x) = &e.expr {
                    self.write(" ");
                    self.expr(Some(x), "");
                }
                for when in &e.whens {
                    self.write(" when ");
                    self.expr(Some(&when.cond), "");
                    self.write(" then ");
                    self.expr(Some(&when.then), "");
                }
                if let Some(x) = &e.else_ {
                    self.write(" else ");
                    self.expr(Some(x), "");
                }
                self.write(" end");
            }
            E::ExtractExpr(e) => {
                self.write("EXTRACT(");
                self.expr(Some(&e.part), "");
                self.write(" FROM ");
                self.expr(Some(&e.expr), "");
                self.write(")");
            }
            E::TypeValue(e) => {
                self.write("<");
                self.typ(&e.value);
                self.write(">");
            }
            E::RegexpExpr(e) => {
                let _ = write!(self.s, "/{}/", e.pattern);
            }
            E::GlobExpr(e) => self.write(&e.pattern),
            E::IndexExpr(e) => {
                self.expr(Some(&e.expr), "");
                self.write("[");
                self.expr(Some(&e.index), "");
                self.write("]");
            }
            E::MatchExpr(e) => {
                self.write("match ");
                self.assignment(e.name.as_ref(), &e.expr);
                if !e.with.is_empty() {
                    self.write(" with ");
                    self.assignments(&e.with);
                }
                for mc in &e.cases {
                    self.write(" when ");
                    self.typ(&mc.typ);
                    self.write(" then ");
                    self.expr(Some(&mc.expr), "");
                }
                if let Some(x) = &e.else_ {
                    self.write(" else ");
                    self.expr(Some(x), "");
                }
                self.write(" end");
            }
            E::TypeAssertExpr(e) => {
                self.expr(Some(&e.expr), "");
                if let ast::Type::TypeUnion(_) = &e.typ {
                    // A union type is formatted in parentheses.
                    self.write(".");
                    self.typ(&e.typ);
                } else {
                    self.write(".(");
                    self.typ(&e.typ);
                    self.write(")");
                }
            }
            E::IsNullExpr(e) => {
                self.expr(Some(&e.expr), "");
                self.write(" IS ");
                if e.not {
                    self.write("NOT ");
                }
                self.write("NULL");
            }
            E::SliceExpr(e) => {
                self.expr(Some(&e.expr), "");
                self.write("[");
                if let Some(x) = &e.from {
                    self.expr(Some(x), "");
                }
                self.write(":");
                if let Some(x) = &e.to {
                    self.expr(Some(x), "");
                }
                self.write("]");
            }
            E::SearchTermExpr(e) => self.write(&e.text),
            E::StarExpr(e) => {
                if !e.table.is_empty() {
                    let q = quoted_name(&e.table);
                    self.write(&q);
                    self.write(".");
                }
                self.write("*");
            }
            E::RecordExpr(e) => {
                self.write("{");
                for (k, elem) in e.elems.iter().enumerate() {
                    if k != 0 {
                        self.write(",");
                    }
                    match elem {
                        ast::RecordElem::FieldElem(f) => {
                            let q = quoted_name(&f.name.text);
                            self.write(&q);
                            if f.opt {
                                self.write("?");
                            }
                            self.write(":");
                            self.expr(Some(&f.value), "");
                        }
                        ast::RecordElem::ExprElem(x) => self.expr(Some(&x.expr), ""),
                        ast::RecordElem::SpreadElem(x) => {
                            self.write("...");
                            self.expr(Some(&x.expr), "");
                        }
                    }
                }
                self.write("}");
            }
            E::CastExpr(e) => {
                self.write("CAST(");
                self.expr(Some(&e.expr), "");
                self.write(" AS ");
                self.typ(&e.typ);
                self.write(")");
            }
            E::SubstringExpr(e) => {
                self.write("SUBSTRING(");
                self.expr(Some(&e.expr), "");
                if let Some(x) = &e.from {
                    self.write(" FROM ");
                    self.expr(Some(x), "");
                }
                if let Some(x) = &e.for_ {
                    self.write(" FOR ");
                    self.expr(Some(x), "");
                }
                self.write(")");
            }
            E::ArrayExpr(e) => {
                self.write("[");
                self.array_elems(&e.elems);
                self.write("]");
            }
            E::SetExpr(e) => {
                self.write("set[");
                self.array_elems(&e.elems);
                self.write("]");
            }
            E::MapExpr(e) => {
                self.write("map{");
                for (k, entry) in e.entries.iter().enumerate() {
                    if k != 0 {
                        self.write(",");
                    }
                    self.expr(Some(&entry.key), "");
                    self.write(":");
                    self.expr(Some(&entry.value), "");
                }
                self.write("}");
            }
            E::SubqueryExpr(e) => {
                let (open, close) = if e.array { ("[", "]") } else { ("(", ")") };
                if e.materialized {
                    self.write("materialized ");
                }
                self.write(open);
                self.write(UNPORTED);
                self.write(close);
            }
            E::ExistsExpr(_) => self.write(UNPORTED),
            E::FStringExpr(e) => {
                self.write("f\"");
                for elem in &e.elems {
                    match elem {
                        ast::FStringElem::FStringExprElem(x) => {
                            self.write("{");
                            self.expr(Some(&x.expr), "");
                            self.write("}");
                        }
                        ast::FStringElem::FStringTextElem(x) => self.write(&x.text),
                    }
                }
                self.write("\"");
            }
            E::BetweenExpr(e) => {
                self.write("(");
                self.expr(Some(&e.expr), "");
                if e.not {
                    self.write(" not");
                }
                self.write(" between ");
                self.expr(Some(&e.lower), "");
                self.write(" and ");
                self.expr(Some(&e.upper), "");
                self.write(")");
            }
            E::SQLTimeExpr(e) => {
                let _ = write!(
                    self.s,
                    "{} {}",
                    e.typ.to_uppercase(),
                    superdb::sup::quoted_string(&e.value.text)
                );
            }
            E::TupleExpr(e) => {
                self.write("(");
                self.exprs(&e.elems);
                self.write(")");
            }
            E::FuncNameExpr(_) => self.write("(unknown expr *ast.FuncNameExpr)"),
            E::LambdaExpr(_) => self.write("(unknown expr *ast.LambdaExpr)"),
        }
    }

    fn func_ref_as_call(&mut self, f: &ast::Expr) {
        match f {
            ast::Expr::FuncNameExpr(f) => self.write(&f.name),
            ast::Expr::LambdaExpr(l) => {
                self.write("(lambda ");
                for (k, id) in l.params.iter().enumerate() {
                    if k > 0 {
                        self.write(",");
                    }
                    self.write(&id.name);
                }
                self.write(":");
                self.expr(Some(&l.expr), "");
                self.write(")");
            }
            _ => self.expr(Some(f), ""),
        }
    }

    fn array_elems(&mut self, elems: &[ast::ArrayElem]) {
        for (k, elem) in elems.iter().enumerate() {
            if k > 0 {
                self.write(",");
            }
            match elem {
                ast::ArrayElem::SpreadElem(x) => {
                    self.write("...");
                    self.expr(Some(&x.expr), "");
                }
                ast::ArrayElem::ExprElem(x) => self.expr(Some(&x.expr), ""),
            }
        }
    }

    fn binary(&mut self, e: &ast::BinaryExpr, parent: &str) {
        match e.op.as_str() {
            "." => {
                if !is_this(&e.lhs) {
                    self.expr(Some(&e.lhs), "");
                    self.write(".");
                }
                self.expr(Some(&e.rhs), "");
            }
            "and" | "or" | "in" => {
                let parens = needs_parens(parent, &e.op);
                self.maybe_write("(", parens);
                self.expr(Some(&e.lhs), &e.op);
                let _ = write!(self.s, " {} ", e.op);
                self.expr(Some(&e.rhs), &e.op);
                self.maybe_write(")", parens);
            }
            _ => {
                let parens = needs_parens(parent, &e.op);
                self.maybe_write("(", parens);
                self.expr(Some(&e.lhs), &e.op);
                self.write(&e.op);
                self.expr(Some(&e.rhs), &e.op);
                self.maybe_write(")", parens);
            }
        }
    }

    fn maybe_write(&mut self, s: &str, b: bool) {
        if b {
            self.write(s);
        }
    }

    fn literal(&mut self, e: &ast::Primitive) {
        match e.typ.as_str() {
            "missing" | "none" | "null" => self.write(&e.typ),
            "string" | "error" => {
                let _ = write!(self.s, "\"{}\"", e.text);
            }
            "regexp" => {
                let _ = write!(self.s, "/{}/", e.text);
            }
            _ => self.write(&e.text),
        }
    }

    fn typ(&mut self, t: &ast::Type) {
        use ast::Type as T;
        super::grow(|| match t {
            T::TypePrimitive(t) => self.write(&t.name),
            T::TypeRecord(t) => {
                self.write("{");
                for (k, f) in t.fields.iter().enumerate() {
                    if k != 0 {
                        self.write(",");
                    }
                    let q = quoted_name(&f.name);
                    let _ = write!(self.s, "{q}:");
                    self.typ(&f.typ);
                }
                self.write("}");
            }
            T::TypeArray(t) => {
                self.write("[");
                self.typ(&t.typ);
                self.write("]");
            }
            T::TypeSet(t) => {
                self.write("set[");
                self.typ(&t.typ);
                self.write("]");
            }
            T::TypeUnion(t) => {
                self.write("(");
                for (k, t) in t.types.iter().enumerate() {
                    if k != 0 {
                        self.write("|");
                    }
                    self.typ(t);
                }
                self.write(")");
            }
            T::TypeEnum(_) => self.write("TBD:ENUM"),
            T::TypeMap(t) => {
                self.write("map{");
                self.typ(&t.key_type);
                self.write(":");
                self.typ(&t.val_type);
                self.write("}");
            }
            T::TypeRef(t) => self.write(&t.name),
            T::TypeError(t) => {
                self.write("error(");
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeOption(t) => {
                self.write("option(");
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeTableRef(t) => {
                let _ = write!(self.s, "ref({},", t.table);
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeSuper(t) => {
                self.write("super(");
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeDecimal(t) => {
                let _ = write!(self.s, "decimal({},{})", t.precision, t.scale);
            }
            T::DateTypeHack(_) => self.write("date"),
        })
    }
}

fn is_this(e: &ast::Expr) -> bool {
    matches!(e, ast::Expr::IDExpr(id) if id.id.name == "this")
}

fn needs_parens(parent: &str, op: &str) -> bool {
    precedence(parent) - precedence(op) < 0
}

fn precedence(op: &str) -> i32 {
    match op {
        "not" => 1,
        "^" => 2,
        "*" | "/" | "%" => 3,
        "+" | "-" => 4,
        "<" | "<=" | ">" | ">=" | "==" | "!=" | "in" => 5,
        "and" => 6,
        "or" => 7,
        _ => 100,
    }
}
