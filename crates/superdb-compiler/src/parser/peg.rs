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
    /// `DerefExpr` uses: the result and end of `DerefExpr` at an offset.
    /// As in Go, it lives for the whole parse.
    pub(super) deref_memo: HashMap<usize, (Option<Expr>, usize)>,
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
    }

    /// pigeon's `addErrAt` for an action's error.
    pub(super) fn add_err_at(&mut self, pos: usize, msg: impl Into<String>) {
        self.errs.push(ActionError {
            pos,
            msg: msg.into(),
        });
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
