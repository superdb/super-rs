//! The parsing machinery that pigeon generates into Go's `parser.go`:
//! matchers for literals, character classes and any character, the
//! predicates, the tracking of the farthest failure (which is where a
//! syntax error is reported), errors from actions, and the memo table of
//! the one left-recursive rule.
//!
//! Go: `compiler/parser/parser.go`, the generated runtime (`parser.failAt`,
//! `parseLitMatcher`, `parseCharClassMatcher`, `parseAnyMatcher`,
//! `parseNotExpr`, `parseAndExpr`, `parseRuleRecursiveLeader`, ...), as
//! pigeon generates it with `-optimize-parser -support-left-recursion`.
//!
//! Each grammar rule is a method of [`Parser`] (in `grammar.rs`) that
//! returns `Some(value)` if it matches and `None` if it doesn't.  A method
//! that fails leaves the position where it was, as each of pigeon's
//! expressions does.  Sequences that may fail part way through are run by
//! [`Parser::seq`] or [`Parser::act`], which restore the position.
//!
//! Only the position of the farthest failure is tracked: Go's error message
//! for a syntax error is just "parse error" at that position, so the
//! expected-token strings that pigeon also collects aren't needed.
//!
//! Beyond pigeon, the runtime bounds the parse (see port/DIVERGENCES.md):
//!
//! - [`Parser::nest`] guards each recursive rule.  It grows the stack as
//!   needed, so the parser never overflows whatever thread it runs on,
//!   and it stops the parse with an error once the nesting (counting the
//!   length of left-deep chains such as `a.b.c` and `1+2+3`, which nest
//!   in the AST) exceeds [`MAX_DEPTH`].
//! - [`Parser::memo`] memoizes a rule that Go's grammar parses again and
//!   again over the same text, which takes time quadratic in the nesting.
//!   A memoized result replays the farthest failure and the errors that
//!   reparsing it would record, so errors stay as Go reports them.  (Where
//!   Go's time is exponential, `grammar.rs` parses a shared prefix once.)
//! - `DerefExpr`'s memo gives its value to the first use rather than
//!   copying it, which would take time quadratic in the nesting.

use std::any::Any;
use std::collections::HashMap;

use crate::ast::{Expr, Loc};

/// An error recorded by an action (pigeon's `addErrAt`): its position and
/// message.  Go reports only the position ("parse error" at it), so the
/// message is for debugging.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionError {
    pub pos: usize,
    pub msg: String,
}

/// The deepest nesting the parser accepts: the depth of recursive rules
/// plus the lengths of the left-deep chains that enclose them.
pub const MAX_DEPTH: usize = 10_000;

/// The message of the error for nesting beyond [`MAX_DEPTH`].
pub const DEPTH_ERROR: &str = "query nested too deeply (over 10000 levels)";

/// The stack the parser keeps in reserve for its own frames.
const RED_ZONE: usize = 1 << 20;
/// The size of a new stack segment.
const STACK_SEGMENT: usize = 64 << 20;
/// The stack to reserve for each level of nesting a tree may have below
/// the current one, so that the AST's recursive `Drop` never overflows
/// when a parse that failed drops what it built.  A level of nesting can
/// hold a few AST nodes, each of which takes a few frames to drop.  A
/// tree is no deeper than the length of its text, nor than `MAX_DEPTH`.
const DROP_PER_LEVEL: usize = 4 << 10;
/// The same for the AST's recursive `Clone`, whose frames are bigger.
const CLONE_PER_LEVEL: usize = 4 << 10;

/// Runs `f` with stack enough for `depth` more levels of nesting: if it
/// isn't there, on a new segment.
fn with_stack_for<R>(depth: usize, per_level: usize, f: impl FnOnce() -> R) -> R {
    let need = depth.saturating_mul(per_level).saturating_add(RED_ZONE);
    stacker::maybe_grow(need, need.max(STACK_SEGMENT), f)
}

/// Runs the parse `f` of a text of `len` bytes, with stack enough for its
/// nesting.
pub fn with_stack<R>(len: usize, f: impl FnOnce() -> R) -> R {
    with_stack_for(len.min(MAX_DEPTH), DROP_PER_LEVEL, f)
}

/// Runs `f`, which clones a result nested `depth` levels, with stack
/// enough for it.
pub(super) fn deep<R>(depth: usize, f: impl FnOnce() -> R) -> R {
    with_stack_for(depth, CLONE_PER_LEVEL, f)
}

/// The memoized rules (see [`Parser::memo`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Rule {
    LambdaExpr,
}

/// The effects of parsing that a memoized result replays: the farthest
/// failures, indexed by whether the matcher recorded its failure (0) or
/// wouldn't have (1) under the inversion in effect when it ran, and the
/// errors from actions.
#[derive(Default)]
struct Effects {
    fail: [usize; 2],
    errs: Vec<ActionError>,
}

struct MemoEntry {
    /// The end of the match, or `None` if the rule failed.
    end: Option<usize>,
    /// The value, once a second use asked for it: the first use takes the
    /// value it computed, so an unshared value is never cloned.
    val: Option<Box<dyn Any>>,
    /// The inversion when the rule ran, for [`Effects::fail`].
    invert: bool,
    effects: Effects,
    /// How much deeper than its start the result nests.
    depth: usize,
}

/// The memo entry of `DerefExpr` at an offset.
pub(super) struct DerefEntry {
    /// The value, while the seed grows or once a second use asked for it.
    pub(super) val: Option<Expr>,
    pub(super) end: usize,
    /// Whether `DerefExpr` matched (so far).
    pub(super) ok: bool,
    /// How much deeper than its start the result nests.
    pub(super) depth: usize,
}

pub struct Parser<'a> {
    pub(super) text: &'a str,
    /// The current byte offset in `text`.
    pub(super) pos: usize,
    /// pigeon's `maxFailPos`: the farthest position at which a matcher
    /// failed (or, inside a not-predicate, succeeded).
    max_fail_pos: usize,
    /// pigeon's `maxFailInvertExpected`, toggled by each not-predicate.
    invert: bool,
    /// Errors from actions (pigeon's `errs`).
    pub(super) errs: Vec<ActionError>,
    /// pigeon's memo table, which only the left-recursive rule
    /// `DerefExpr` uses.  As in Go, it lives for the whole parse.
    pub(super) deref_memo: HashMap<usize, DerefEntry>,
    /// The memo table of the rules in [`Rule`].
    memo: HashMap<(Rule, usize), MemoEntry>,
    /// The effects since the innermost memoized rule began.
    effects: Effects,
    /// The nesting of [`Parser::nest`].
    pub(super) depth: usize,
    /// The deepest nesting of a result so far, chains included (a high
    /// water mark).
    pub(super) high: usize,
    /// The links of the innermost chain so far (see [`Parser::chain`]).
    links: usize,
    /// The error that stopped the parse, after which nothing matches.
    pub(super) fatal: Option<ActionError>,
}

impl<'a> Parser<'a> {
    pub fn new(text: &'a str) -> Parser<'a> {
        Parser {
            text,
            pos: 0,
            max_fail_pos: 0,
            invert: false,
            errs: Vec::new(),
            deref_memo: HashMap::new(),
            memo: HashMap::new(),
            effects: Effects::default(),
            depth: 0,
            high: 0,
            links: 0,
            fatal: None,
        }
    }

    /// The position of the farthest failure.
    pub fn max_fail_pos(&self) -> usize {
        self.max_fail_pos
    }

    /// pigeon's `failAt`: records the failure (or, inverted, the success)
    /// of a matcher that started at `pos`.
    fn fail_at(&mut self, fail: bool, pos: usize) {
        if fail == self.invert && pos > self.max_fail_pos {
            self.max_fail_pos = pos;
        }
        let f = &mut self.effects.fail[(fail != self.invert) as usize];
        *f = (*f).max(pos);
    }

    /// pigeon's `addErrAt` for an action's error.
    pub(super) fn add_err_at(&mut self, pos: usize, msg: impl Into<String>) {
        let e = ActionError {
            pos,
            msg: msg.into(),
        };
        self.effects.errs.push(e.clone());
        self.errs.push(e);
    }

    /// Accounts for a memoized result nested `depth` levels, used at the
    /// current depth.  Beyond [`MAX_DEPTH`], it stops the parse.
    pub(super) fn reuse(&mut self, depth: usize) -> bool {
        let high = self.depth + depth;
        if high > MAX_DEPTH {
            self.stop(DEPTH_ERROR);
            return false;
        }
        self.high = self.high.max(high);
        true
    }

    /// Stops the parse with an error at the current position.
    pub(super) fn stop(&mut self, msg: &str) {
        if self.fatal.is_none() {
            self.fatal = Some(ActionError {
                pos: self.pos,
                msg: msg.into(),
            });
        }
    }

    /// Runs the recursive rule `f` one level deeper, with stack to spare.
    /// Beyond [`MAX_DEPTH`], it stops the parse.
    pub(super) fn nest<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        if self.fatal.is_some() {
            return None;
        }
        if self.depth >= MAX_DEPTH {
            self.stop(DEPTH_ERROR);
            return None;
        }
        self.depth += 1;
        self.high = self.high.max(self.depth);
        let levels = (MAX_DEPTH - self.depth).min(self.text.len() - self.pos);
        let r = with_stack_for(levels, DROP_PER_LEVEL, || f(self));
        self.depth -= 1;
        r
    }

    /// Parses a left-deep chain with `f`, which calls [`Parser::link`] for
    /// each link after the first element.  Each link nests the chain a
    /// level deeper in the AST.
    pub(super) fn chain<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let saved = (self.high, self.links);
        self.high = self.depth;
        self.links = 0;
        let r = f(self);
        let high = self.high + if r.is_some() { self.links } else { 0 };
        self.high = saved.0.max(high);
        self.links = saved.1;
        r
    }

    /// Counts a link of a chain (see [`Parser::chain`]) that began at
    /// `start`.  Beyond [`MAX_DEPTH`], it stops the parse there.
    pub(super) fn link(&mut self, start: usize) -> Option<()> {
        self.links += 1;
        if self.high + self.links > MAX_DEPTH {
            self.pos = start;
            self.stop(DEPTH_ERROR);
            return None;
        }
        Some(())
    }

    /// Memoizes `rule` (whose parsing is `f`) at the current position.
    ///
    /// A memoized result has the same effect on errors as Go's reparsing
    /// of the rule: it records the same farthest failures, under the
    /// inversion now in effect, and the same errors.  Effects inside a
    /// `DerefExpr` that was parsed aren't replayed (see
    /// [`Parser::deref_effects`]), as Go's reparse finds `DerefExpr` in its
    /// memo.
    ///
    /// The first use takes the value; one after that parses the rule again
    /// (with no effect) to get it, and then keeps a copy.
    pub(super) fn memo<T: Clone + 'static>(
        &mut self,
        rule: Rule,
        mut f: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<T> {
        if self.fatal.is_some() {
            return None;
        }
        let start = self.pos;
        let key = (rule, start);
        if let Some(e) = self.memo.get(&key) {
            let swap = (e.invert != self.invert) as usize;
            let fail = [e.effects.fail[swap], e.effects.fail[1 - swap]];
            let errs = e.effects.errs.clone();
            let (end, depth) = (e.end, e.depth);
            let val = e
                .val
                .as_ref()
                .map(|v| deep(depth, || v.downcast_ref::<T>().expect("memo type").clone()));
            if fail[0] > self.max_fail_pos {
                self.max_fail_pos = fail[0];
            }
            for i in 0..2 {
                self.effects.fail[i] = self.effects.fail[i].max(fail[i]);
            }
            self.effects.errs.extend(errs.iter().cloned());
            self.errs.extend(errs);
            let end = end?;
            if !self.reuse(depth) {
                return None;
            }
            let v = match val {
                Some(v) => v,
                None => {
                    let v = self.quietly(&mut f)?;
                    let e = self.memo.get_mut(&key).unwrap();
                    e.val = Some(Box::new(deep(depth, || v.clone())));
                    v
                }
            };
            self.pos = end;
            return Some(v);
        }
        let saved = std::mem::take(&mut self.effects);
        let saved_high = self.high;
        self.high = self.depth;
        let invert = self.invert;
        let r = f(self);
        let effects = std::mem::replace(&mut self.effects, saved);
        let depth = self.high - self.depth;
        self.high = saved_high.max(self.high);
        for i in 0..2 {
            self.effects.fail[i] = self.effects.fail[i].max(effects.fail[i]);
        }
        self.effects.errs.extend(effects.errs.iter().cloned());
        if self.fatal.is_some() {
            return None;
        }
        self.memo.insert(
            key,
            MemoEntry {
                end: r.as_ref().map(|_| self.pos),
                val: None,
                invert,
                effects,
                depth,
            },
        );
        r
    }

    /// Parses with `f` from the current position to get a value whose
    /// effects were already recorded: the farthest failure, errors and
    /// effects are left as they were.
    pub(super) fn quietly<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let start = self.pos;
        let max_fail_pos = self.max_fail_pos;
        let nerrs = self.errs.len();
        let effects = std::mem::take(&mut self.effects);
        let high = self.high;
        let r = f(self);
        self.max_fail_pos = max_fail_pos;
        self.errs.truncate(nerrs);
        self.effects = effects;
        self.high = high;
        self.pos = start;
        r
    }

    /// Runs `f`, the parse of `DerefExpr` on a miss, keeping its effects
    /// out of the enclosing memoized rule's: Go's reparse of that rule
    /// finds `DerefExpr` in its memo and so records none of them.
    pub(super) fn deref_effects<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::take(&mut self.effects);
        let r = f(self);
        self.effects = saved;
        r
    }

    /// Records an error where Go's action would panic (e.g., on a failed
    /// type assertion), which crashes Go's `super`.  See
    /// port/DIVERGENCES.md.
    pub(super) fn go_panic(&mut self, pos: usize, msg: &str) {
        self.add_err_at(pos, format!("Go panics here: {msg}"));
    }

    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    /// Matches the literal `s` (pigeon's `parseLitMatcher`).
    pub(super) fn lit(&mut self, s: &str) -> Option<()> {
        if self.fatal.is_some() {
            return None;
        }
        let start = self.pos;
        if self.text[start..].starts_with(s) {
            self.pos += s.len();
            self.fail_at(true, start);
            Some(())
        } else {
            self.fail_at(false, start);
            None
        }
    }

    /// Matches the case-insensitive literal `want` (pigeon's `"..."i`),
    /// which must be in lower case: each input character is lowered as by
    /// Go's `unicode.ToLower` and compared.
    pub(super) fn lit_i(&mut self, want: &str) -> Option<()> {
        if self.fatal.is_some() {
            return None;
        }
        let start = self.pos;
        let mut end = start;
        let mut input = self.text[start..].chars();
        for w in want.chars() {
            match input.next() {
                Some(c) if go_to_lower(c) == w => end += c.len_utf8(),
                _ => {
                    self.fail_at(false, start);
                    return None;
                }
            }
        }
        self.pos = end;
        self.fail_at(true, start);
        Some(())
    }

    /// Matches a character for which `f` is true (pigeon's
    /// `parseCharClassMatcher`; an inverted class is a negated `f`).
    pub(super) fn class(&mut self, f: impl Fn(char) -> bool) -> Option<char> {
        if self.fatal.is_some() {
            return None;
        }
        let start = self.pos;
        match self.peek() {
            Some(c) if f(c) => {
                self.pos += c.len_utf8();
                self.fail_at(true, start);
                Some(c)
            }
            _ => {
                self.fail_at(false, start);
                None
            }
        }
    }

    /// Matches a character in the sorted `ranges`.
    pub(super) fn ranges(&mut self, ranges: &[(char, char)]) -> Option<char> {
        self.class(|c| in_ranges(ranges, c))
    }

    /// Matches any character (pigeon's `.`).
    pub(super) fn any(&mut self) -> Option<char> {
        self.class(|_| true)
    }

    /// The not-predicate `!e`.
    pub(super) fn not<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<()> {
        let pt = self.pos;
        self.invert = !self.invert;
        let r = f(self);
        self.invert = !self.invert;
        self.pos = pt;
        match r {
            Some(_) => None,
            None => Some(()),
        }
    }

    /// The and-predicate `&e`.
    pub(super) fn and<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<()> {
        let pt = self.pos;
        let r = f(self);
        self.pos = pt;
        r.map(|_| ())
    }

    /// Runs a sequence, restoring the position if it fails.
    pub(super) fn seq<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let start = self.pos;
        let r = f(self);
        if r.is_none() {
            self.pos = start;
        }
        r
    }

    /// Runs a sequence with an action: `f` gets the start position, for
    /// [`Parser::loc`] and [`Parser::text`] (Go's `c`), and computes the
    /// action's value after matching.
    pub(super) fn act<T>(&mut self, f: impl FnOnce(&mut Self, usize) -> Option<T>) -> Option<T> {
        let start = self.pos;
        let r = f(self, start);
        if r.is_none() {
            self.pos = start;
        }
        r
    }

    /// `e*`
    pub(super) fn star<T>(&mut self, mut f: impl FnMut(&mut Self) -> Option<T>) -> Vec<T> {
        let mut vals = Vec::new();
        while let Some(v) = self.seq(&mut f) {
            vals.push(v);
        }
        vals
    }

    /// `e+`
    pub(super) fn plus<T>(&mut self, f: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let vals = self.star(f);
        if vals.is_empty() { None } else { Some(vals) }
    }

    /// Go's `loc(c)`: the location of the text matched since `start`.
    pub(super) fn loc(&self, start: usize) -> Loc {
        Loc::new(start as i64, self.pos as i64 - 1)
    }

    /// Go's `string(c.text)`: the text matched since `start`.
    pub(super) fn text(&self, start: usize) -> String {
        self.text[start..self.pos].to_string()
    }
}

/// Returns the first value of the alternatives that matches, as pigeon's
/// ordered choice does.
macro_rules! choice {
    ($($alt:expr),+ $(,)?) => {
        'choice: {
            $( if let Some(v) = $alt { break 'choice Some(v); } )+
            None
        }
    };
}
pub(super) use choice;

fn in_ranges(ranges: &[(char, char)], c: char) -> bool {
    let i = ranges.partition_point(|&(_, hi)| hi < c);
    i < ranges.len() && ranges[i].0 <= c
}

/// Go's `unicode.ToLower`, as far as it matters for comparing with the
/// grammar's case-insensitive literals and classes, which are ASCII: the
/// non-ASCII characters whose lower case is ASCII are the Kelvin sign and
/// the dotted capital I.
fn go_to_lower(c: char) -> char {
    match c {
        '\u{212A}' => 'k',
        '\u{0130}' => 'i',
        _ => c.to_ascii_lowercase(),
    }
}

/// Go's `unicode.ToLower` for a case-insensitive character class.
pub(super) fn lower(c: char) -> char {
    go_to_lower(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let r = [('a', 'c'), ('x', 'x')];
        assert!(in_ranges(&r, 'a') && in_ranges(&r, 'b') && in_ranges(&r, 'x'));
        assert!(!in_ranges(&r, 'd') && !in_ranges(&r, 'w') && !in_ranges(&r, 'y'));
    }

    #[test]
    fn fail_pos_inverts_in_not() {
        let mut p = Parser::new("abc");
        p.lit("ab").unwrap();
        // A literal that matches inside a not-predicate counts as a
        // failure at its start.
        assert!(p.not(|p| p.lit("c")).is_none());
        assert_eq!(p.max_fail_pos(), 2);
        // One that fails inside a not-predicate doesn't.
        let mut p = Parser::new("abc");
        assert!(p.not(|p| p.lit("abx")).is_some());
        assert_eq!(p.max_fail_pos(), 0);
    }

    #[test]
    fn lit_i_lowers_kelvin() {
        let mut p = Parser::new("\u{212A}ey");
        assert!(p.lit_i("key").is_some());
        assert_eq!(p.pos, 5);
    }
}
