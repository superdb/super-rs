//! Searching values for strings and search terms (Go's
//! `runtime/expr/search.go`), matching strings (Go's `stringMatch` in
//! `matcher.go`), and the string matchers of `matcher.go` with the
//! helpers they use from `runtime/sam/expr/filter.go`.
//!
//! Go's `NewRegexpMatcher` avoids the regexp engine for a pattern that is
//! a literal, or a literal ignoring case, with substring searches that
//! give the same results as the engine.  Here the engine always runs (it
//! has its own literal fast paths), which gives the same results except
//! for a literal with a surrogate escape, which Go searches for as U+FFFD
//! (a Go bug; see port/DIVERGENCES.md).

use std::sync::Arc;

use superdb::{Type, Value};
use superdb_regexp::Regexp;
use superdb_vector::scode::Prefix;
use superdb_vector::types::{TypeView, view};
use superdb_vector::{
    APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Bool, Const, Kind, Null, StringVec,
    ip_value, or, pick, under, under_option, unwrap_view_or_const,
};

use super::compare::Compare;
use super::function::math::network::contains as net_contains;
use super::logic::flatten_bool;
use super::{BoxEval, CATCH_ALL, CATCH_OPTION, apply_all, catch};
use crate::context::Context;

/// Tests strings of a flat string vector: all of them if `index` is
/// `None`, and otherwise only the strings at the slots in `index`, in that
/// order (Go's `StringMatcher`).  The result has one value for each
/// string tested.
pub trait StringMatcher: Send {
    #[allow(missing_docs)]
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool;
}

/// Applies `pred` to the bytes of each string a [`StringMatcher`] tests
/// (Go's loops over `matchLen` and `matchSlot`).
fn match_each(vec: &StringVec, index: Option<&[u32]>, pred: impl Fn(&[u8]) -> bool) -> Bool {
    let n = index.map_or(vec.len(), |index| index.len() as u32);
    let mut out = Bool::new_false(n);
    let table = vec.table();
    for k in 0..n {
        let slot = index.map_or(k, |index| index[k as usize]);
        if pred(table.bytes(slot)) {
            out.bits.set(k);
        }
    }
    out
}

/// Go's `regexpMatcher` (what `NewRegexpMatcher` returns).
pub struct RegexpMatcher(pub Regexp);

impl StringMatcher for RegexpMatcher {
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool {
        let n = index.map_or(vec.len(), |index| index.len() as u32);
        let mut out = Bool::new_false(n);
        for k in 0..n {
            let slot = index.map_or(k, |index| index[k as usize]);
            if self.0.is_match(&vec.value(slot)) {
                out.bits.set(k);
            }
        }
        out
    }
}

/// How a [`LiteralMatcher`] compares a string with its literal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiteralOp {
    /// The string contains the literal (Go's `containsMatcher`).
    Contains,
    /// The string is the literal (Go's `equalMatcher`).
    Equal,
    /// The string starts with the literal (Go's `prefixMatcher`).
    Prefix,
    /// The string ends with the literal (Go's `suffixMatcher`).
    Suffix,
}

/// Matches strings against a literal, byte for byte, as its [`LiteralOp`]
/// says (Go's `NewContainsMatcher`, `NewEqualMatcher`, `NewPrefixMatcher`
/// and `NewSuffixMatcher`).
pub struct LiteralMatcher {
    op: LiteralOp,
    lit: Vec<u8>,
}

impl LiteralMatcher {
    /// A matcher for strings that relate to `lit` as `op` says.
    pub fn new(op: LiteralOp, lit: &str) -> LiteralMatcher {
        LiteralMatcher {
            op,
            lit: lit.as_bytes().to_vec(),
        }
    }
}

impl StringMatcher for LiteralMatcher {
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool {
        let lit = &self.lit[..];
        match self.op {
            LiteralOp::Contains => match_each(vec, index, |s| contains_bytes(s, lit)),
            LiteralOp::Equal => match_each(vec, index, |s| s == lit),
            LiteralOp::Prefix => match_each(vec, index, |s| s.starts_with(lit)),
            LiteralOp::Suffix => match_each(vec, index, |s| s.ends_with(lit)),
        }
    }
}

/// Go's `bytes.Contains`.
fn contains_bytes(s: &[u8], lit: &[u8]) -> bool {
    lit.is_empty() || s.windows(lit.len()).any(|w| w == lit)
}

/// Matches strings containing a literal, ignoring case as Go's
/// `StringContainsFold` does (Go's `NewContainsFoldMatcher`).
pub struct ContainsFoldMatcher {
    lit: Vec<u8>,
}

impl ContainsFoldMatcher {
    /// A matcher for strings containing `lit`, ignoring case.
    pub fn new(lit: &str) -> ContainsFoldMatcher {
        ContainsFoldMatcher {
            lit: lit.as_bytes().to_vec(),
        }
    }
}

impl StringMatcher for ContainsFoldMatcher {
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool {
        match_each(vec, index, |s| string_contains_fold(s, &self.lit))
    }
}

/// Go's `StringContainsFold` (in `runtime/sam/expr/filter.go`): whether
/// some run of `b.len()` bytes of `a`, starting at any byte, equals `b`
/// ignoring case as Go's `strings.EqualFold` does.  Since the runs have
/// `b`'s length in bytes, a case variant whose UTF-8 encoding has another
/// length (e.g., the Kelvin sign for "k") never matches.
pub fn string_contains_fold(a: &[u8], b: &[u8]) -> bool {
    if b.len() > a.len() {
        return false;
    }
    (0..=a.len() - b.len()).any(|i| equal_fold(&a[i..i + b.len()], b))
}

/// Go's `utf8.DecodeRune`: the rune at the start of `b` and its length in
/// bytes, or U+FFFD and 1 for an invalid encoding (`b` must not be empty).
fn decode_rune(b: &[u8]) -> (u32, usize) {
    let n = match b[0] {
        0..=0x7f => return (u32::from(b[0]), 1),
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return (0xfffd, 1),
    };
    match b.get(..n).map(std::str::from_utf8) {
        Some(Ok(s)) => (s.chars().next().map_or(0xfffd, u32::from), n),
        _ => (0xfffd, 1),
    }
}

/// Go's `strings.EqualFold`: whether `s` and `t`, read as UTF-8 (each
/// invalid byte as U+FFFD), are equal under simple Unicode case folding.
pub fn equal_fold(s: &[u8], t: &[u8]) -> bool {
    let (mut s, mut t) = (s, t);
    while !s.is_empty() && !t.is_empty() {
        let (mut sr, ss) = decode_rune(s);
        let (mut tr, ts) = decode_rune(t);
        s = &s[ss..];
        t = &t[ts..];
        if tr == sr {
            continue;
        }
        // Make sr < tr to simplify what follows.
        if tr < sr {
            std::mem::swap(&mut tr, &mut sr);
        }
        // Fast check for ASCII.
        if tr < 0x80 {
            // ASCII only, sr/tr must be upper/lower case.
            if (u32::from(b'A')..=u32::from(b'Z')).contains(&sr) && tr == sr + 32 {
                continue;
            }
            return false;
        }
        // General case.  SimpleFold(x) returns the next equivalent rune
        // > x or wraps around to smaller values.
        let mut r = superdb_regexp::unicode::simple_fold(sr);
        while r != sr && r < tr {
            r = superdb_regexp::unicode::simple_fold(r);
        }
        if r == tr {
            continue;
        }
        return false;
    }
    s.is_empty() && t.is_empty()
}

/// Go's `matchStrings`: applies `m` to `vec`, which must be a vector of
/// strings, testing each value of a dictionary or constant once.
fn match_strings(m: &dyn StringMatcher, vec: &Any) -> Bool {
    match vec {
        Any::String(s) => m.match_strings(s, None),
        Any::View(v) => match &v.any {
            Any::String(s) => m.match_strings(s, Some(&v.index)),
            any => match_strings(m, &pick(any, &v.index)),
        },
        Any::Const(c) => {
            if match_strings(m, &c.any).is_set(0) {
                Bool::new_true(vec.len())
            } else {
                Bool::new_false(vec.len())
            }
        }
        Any::Dict(d) => {
            let vals = match_strings(m, &d.any);
            let mut out = Bool::new_false(vec.len());
            for (i, &k) in d.index.iter().enumerate() {
                if vals.is_set(u32::from(k)) {
                    out.bits.set(i as u32);
                }
            }
            out
        }
        // Go panics on any other vector.
        _ => Bool::new_false(vec.len()),
    }
}

/// True for values containing a string that a matcher matches, looking
/// into records, arrays, sets, maps, errors, and options (Go's `search`).
/// For a search term, `term` tests the values that aren't strings.
pub struct Search {
    sctx: superdb::Context,
    m: Box<dyn StringMatcher>,
    term: Option<TermValue>,
    e: BoxEval,
}

impl Search {
    /// Go's `NewSearch`: searches the values of `e` for strings that `m`
    /// matches.
    pub fn new(sctx: &superdb::Context, m: Box<dyn StringMatcher>, e: BoxEval) -> Search {
        Search {
            sctx: sctx.clone(),
            m,
            term: None,
            e,
        }
    }

    /// Go's `NewTermSearch`: searches the values of `e` for a search term
    /// whose text is `text` and whose value is `val`, which isn't a
    /// string.  It matches strings containing `text` (ignoring case), IP
    /// addresses in `val` if `val` is a network, and values equal to
    /// `val`.
    pub fn new_term(rctx: &Arc<Context>, text: &str, val: Value, e: BoxEval) -> Search {
        let net = match &val {
            Value::Net(ip, bits) => Some((*ip, *bits)),
            _ => None,
        };
        let term = TermValue {
            sctx: rctx.sctx.clone(),
            val,
            net,
            eq: Compare::new_lenient(rctx, "=="),
        };
        Search {
            sctx: rctx.sctx.clone(),
            m: Box::new(ContainsFoldMatcher::new(text)),
            term: Some(term),
            e,
        }
    }

    fn apply_eval(&mut self, vec: Any) -> Any {
        apply_all(
            APPLY_RIP_SUPERS | APPLY_RIP_UNIONS | APPLY_RIP_OPTIONS,
            |vecs| superdb_vector::stack::grow(|| self.eval_one(&vecs[0])),
            vec![vec],
        )
    }

    fn eval_one(&mut self, vec: &Any) -> Any {
        let vec = under(vec);
        // Search doesn't defuse so check for missings (and none never
        // matches a search).
        if matches!(vec.kind(), Kind::Missing | Kind::None) {
            return Bool::new_false(vec.len()).into();
        }
        let typ = vec.typ();
        if let TypeView::Primitive(_) = view(&typ) {
            if typ == Type::STRING {
                return match_strings(self.m.as_ref(), vec).into();
            }
            if let Some(term) = &mut self.term {
                return term.match_vec(vec);
            }
            return Bool::new_false(vec.len()).into();
        }
        let n = vec.len();
        let (vec, index) = unwrap_view_or_const(vec);
        let picked = |v: &Any| match &index {
            Some(index) => pick(v, index),
            None => v.clone(),
        };
        match vec {
            Any::Record(r) => {
                let mut out = Bool::new_false(n);
                for f in &r.fields {
                    let vec2 = self.apply_eval(picked(f));
                    if vec2.kind() != Kind::Null {
                        out = or(&out, &flatten_bool(&vec2));
                    }
                }
                out.into()
            }
            Any::Array(a) => self
                .eval_for_list(&a.values, &a.offsets, index.as_deref(), n)
                .into(),
            Any::Set(s) => self
                .eval_for_list(&s.values, &s.offsets, index.as_deref(), n)
                .into(),
            Any::Map(m) => or(
                &self.eval_for_list(&m.keys, &m.offsets, index.as_deref(), n),
                &self.eval_for_list(&m.values, &m.offsets, index.as_deref(), n),
            )
            .into(),
            // Go searches all of the values of an error or option even if
            // a view selects some of them, giving a result of the wrong
            // length; here only the selected values are searched.
            Any::Error(e) => self.apply_eval(picked(&e.vals)),
            Any::Option(o) => {
                if let Any::None(none) = &o.any {
                    return Bool::new_false(none.len()).into();
                }
                self.apply_eval(picked(&o.any))
            }
            // Enums, and anything Go would panic on.
            _ => Bool::new_false(n).into(),
        }
    }

    /// Go's `evalForList`: searches the elements of lists once and
    /// returns, for each list, whether any of its elements matched.
    fn eval_for_list(&mut self, vec: &Any, offsets: &[u32], index: Option<&[u32]>, n: u32) -> Bool {
        let inner = flatten_bool(&self.apply_eval(vec.clone()));
        let mut out = Bool::new_false(n);
        for j in 0..n {
            let idx = index.map_or(j, |index| index[j as usize]) as usize;
            if (offsets[idx]..offsets[idx + 1]).any(|k| inner.is_set(k)) {
                out.bits.set(j);
            }
        }
        out
    }
}

impl super::Evaluator for Search {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.e.eval(this);
        apply_all(
            APPLY_RIP_SUPERS | APPLY_RIP_UNIONS,
            |vecs| {
                if let Some(out) = catch(&self.sctx, CATCH_ALL & !CATCH_OPTION, &vecs[0], "search")
                {
                    return out;
                }
                self.apply_eval(vecs[0].clone())
            },
            vec![vec],
        )
    }
}

/// Tests values that aren't strings for a search term (Go's `termValue`).
struct TermValue {
    sctx: superdb::Context,
    val: Value,
    /// The term's network, if its value is a net.
    net: Option<Prefix>,
    eq: Compare,
}

impl TermValue {
    /// Go's `termValue.match`.
    fn match_vec(&mut self, vec: &Any) -> Any {
        if let Some(net) = self.net.as_ref().filter(|_| vec.kind() == Kind::Ip) {
            let mut out = Bool::new_false(vec.len());
            for i in 0..vec.len() {
                if net_contains(net, &ip_value(vec, i)) {
                    out.bits.set(i);
                }
            }
            return out.into();
        }
        if matches!(self.val, Value::Null) {
            return Null::new(vec.len()).into();
        }
        let val = Const::from_super_value(&self.sctx, &self.val, vec.len());
        self.eq.compare(vec, &val.into())
    }
}

/// True for strings that a matcher matches (Go's `stringMatch`).  Unlike
/// [`Search`], it doesn't look into other values.
pub struct StringMatch {
    sctx: superdb::Context,
    name: String,
    m: Box<dyn StringMatcher>,
    e: BoxEval,
}

impl StringMatch {
    /// Go's `NewStringMatch`: matches the strings of `e` with `m`, where
    /// `name` identifies the operation in errors.
    pub fn new(
        sctx: &superdb::Context,
        name: &str,
        m: Box<dyn StringMatcher>,
        e: BoxEval,
    ) -> StringMatch {
        StringMatch {
            sctx: sctx.clone(),
            name: name.to_string(),
            m,
            e,
        }
    }

    fn apply(&self, vec: Any) -> Any {
        apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS | APPLY_RIP_OPTIONS,
            |vecs| superdb_vector::stack::grow(|| self.eval_one(&vecs[0])),
            vec![vec],
        )
    }

    fn eval_one(&self, vec: &Any) -> Any {
        // Catch per type, after apply has split up any dynamic vector, so
        // a null or error in mixed-type input is caught like one in
        // uniform input.
        if let Some(out) = catch(&self.sctx, CATCH_ALL & !CATCH_OPTION, vec, &self.name) {
            return out;
        }
        let vec = under(vec);
        match vec.kind() {
            Kind::String => match_strings(self.m.as_ref(), vec).into(),
            Kind::Option => {
                // Match the string in a some.  A none matches nothing.
                // (apply has ripped the option, so it's all some or all
                // none.)
                let opt = under_option(vec);
                if let Any::None(_) = &opt.any {
                    return Bool::new_false(vec.len()).into();
                }
                self.apply(opt.any.clone())
            }
            _ => Const::new_bool(false, vec.len()).into(),
        }
    }
}

impl super::Evaluator for StringMatch {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.e.eval(this);
        self.apply(vec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_fold_matches_go() {
        // Results of Go's strings.EqualFold.
        assert!(equal_fold(b"Go", b"GO"));
        assert!(equal_fold("σας".as_bytes(), "ΣΑΣ".as_bytes()));
        assert!(equal_fold("ς".as_bytes(), "Σ".as_bytes()));
        // The Kelvin sign folds to k, though its encoding is longer.
        assert!(equal_fold("\u{212a}".as_bytes(), b"k"));
        assert!(equal_fold("ſ".as_bytes(), b"S"));
        // Dotted capital I has no simple fold.
        assert!(!equal_fold("İ".as_bytes(), b"i"));
        assert!(!equal_fold(b"ab", b"a"));
        assert!(!equal_fold(b"a", b"b"));
        // An invalid byte reads as U+FFFD.
        assert!(equal_fold(b"\xff", "\u{fffd}".as_bytes()));
        assert!(!equal_fold(b"\xff\xff", "\u{fffd}".as_bytes()));
    }

    #[test]
    fn contains_fold_compares_runs_of_the_literal_length() {
        assert!(string_contains_fold(b"xKy", b"k"));
        assert!(string_contains_fold("xky".as_bytes(), "K".as_bytes()));
        // Go's StringContainsFold misses a case variant of another length.
        assert!(!string_contains_fold("x\u{212a}y".as_bytes(), b"k"));
        assert!(string_contains_fold(b"abc", b""));
        assert!(!string_contains_fold(b"", b"a"));
    }

    #[test]
    fn literal_matchers() {
        let mut v = StringVec::new_empty(3);
        for s in ["foo", "xfoo", "foox"] {
            v.append(s);
        }
        let bits = |m: &dyn StringMatcher, index: Option<&[u32]>| {
            let out = m.match_strings(&v, index);
            let n = index.map_or(v.len(), |index| index.len() as u32);
            (0..n).map(|i| out.is_set(i)).collect::<Vec<_>>()
        };
        let m = |op| LiteralMatcher::new(op, "foo");
        assert_eq!(bits(&m(LiteralOp::Equal), None), [true, false, false]);
        assert_eq!(bits(&m(LiteralOp::Prefix), None), [true, false, true]);
        assert_eq!(bits(&m(LiteralOp::Suffix), None), [true, true, false]);
        assert_eq!(bits(&m(LiteralOp::Contains), None), [true, true, true]);
        assert_eq!(bits(&m(LiteralOp::Suffix), Some(&[2, 1])), [false, true]);
        let fold = ContainsFoldMatcher::new("FOOX");
        assert_eq!(bits(&fold, None), [false, false, true]);
    }
}
