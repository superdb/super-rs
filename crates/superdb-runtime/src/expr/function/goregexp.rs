//! Go's regular expressions (the `regexp` and `regexp/syntax` packages,
//! RE2 syntax) on the `regex` crate.
//!
//! Go's syntax and the `regex` crate's differ in places, so a pattern is
//! parsed here as Go's `regexp/syntax` parser parses it, reporting the
//! errors Go reports (code and offending text), and translated into an
//! equivalent pattern for the `regex` crate:
//!
//! - `\d`, `\s`, `\w` and `\b` are ASCII in Go (and `\s` excludes `\v`),
//!   so they become explicit ASCII classes and `(?-u:\b)`.
//! - Every literal is written as a `\x{...}` escape (or a plain ASCII
//!   letter or digit), so Go's escapes (octal, `\Q...\E`, any escaped
//!   punctuation such as `\<`) and the `regex` crate's extra class syntax
//!   (nested classes, `&&`, `--`, `~~`) don't collide.
//! - Every class (`[...]`, `\pN`, `\p{Name}`, `\d`, `[:alpha:]`) is
//!   computed here as Go computes it, from Go's Unicode tables
//!   ([`gounicode`](super::gounicode), Unicode 17.0 for Go 1.27), and
//!   written as explicit ranges, so it doesn't depend on the `regex`
//!   crate's Unicode version (or its `\p{Greek}`, which is the script
//!   extension, not the script).
//! - Case folding (`(?i)`) is done here too, with Go's `unicode.SimpleFold`
//!   orbits: a literal becomes the class of its orbit, and classes are
//!   folded as Go folds them (e.g., `(?i)\w` matches U+212A, the Kelvin
//!   sign, and `(?i)\p{Lo}` isn't folded at all), so the `regex` crate's
//!   own case folding is never used.
//! - Capture groups are unnamed in the translation: Go allows names the
//!   `regex` crate doesn't (e.g., a leading digit) and duplicates, so names
//!   are kept here for [`Regexp::replace_all`]'s `$name`.
//! - `(?U)` is tracked here, and each repetition is written greedy or
//!   lazy explicitly; Go applies a repetition to a flag group's preceding
//!   atom (`a(?i)*`) and repeats empty-width assertions (`^*`), so each
//!   repeated atom is wrapped in `(?:...)`.
//!
//! Matching semantics (leftmost-first, submatches, empty matches in
//! `ReplaceAll`) are the same.  Known gap: Go's limits on expression size
//! and nesting (`expression too large`, `expression nests too deeply`) are
//! approximated.

use std::fmt;

use super::gounicode::{self, MAX_RUNE};

/// Go's `syntax.ErrorCode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum ErrorCode {
    InternalError,
    InvalidCharClass,
    InvalidCharRange,
    InvalidEscape,
    InvalidNamedCapture,
    InvalidPerlOp,
    InvalidRepeatOp,
    InvalidRepeatSize,
    InvalidUtf8,
    MissingBracket,
    MissingParen,
    MissingRepeatArgument,
    TrailingBackslash,
    UnexpectedParen,
    NestingDepth,
    Large,
}

impl ErrorCode {
    /// Go's `ErrorCode.String`.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::InternalError => "regexp/syntax: internal error",
            ErrorCode::InvalidCharClass => "invalid character class",
            ErrorCode::InvalidCharRange => "invalid character class range",
            ErrorCode::InvalidEscape => "invalid escape sequence",
            ErrorCode::InvalidNamedCapture => "invalid named capture",
            ErrorCode::InvalidPerlOp => "invalid or unsupported Perl syntax",
            ErrorCode::InvalidRepeatOp => "invalid nested repetition operator",
            ErrorCode::InvalidRepeatSize => "invalid repeat count",
            ErrorCode::InvalidUtf8 => "invalid UTF-8",
            ErrorCode::MissingBracket => "missing closing ]",
            ErrorCode::MissingParen => "missing closing )",
            ErrorCode::MissingRepeatArgument => "missing argument to repetition operator",
            ErrorCode::TrailingBackslash => "trailing backslash at end of expression",
            ErrorCode::UnexpectedParen => "unexpected )",
            ErrorCode::NestingDepth => "expression nests too deeply",
            ErrorCode::Large => "expression too large",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Go's `syntax.Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    /// The kind of error.
    pub code: ErrorCode,
    /// The offending part of the expression.
    pub expr: String,
}

impl SyntaxError {
    fn new(code: ErrorCode, expr: &str) -> SyntaxError {
        SyntaxError {
            code,
            expr: expr.to_string(),
        }
    }
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error parsing regexp: {}: `{}`", self.code, self.expr)
    }
}

impl std::error::Error for SyntaxError {}

/// A compiled Go regular expression (Go's `regexp.Regexp`).
#[derive(Clone, Debug)]
pub struct Regexp {
    re: regex::Regex,
    expr: String,
    /// The name of each capture group, "" for an unnamed one, with the
    /// whole match (group 0) first (Go's `SubexpNames`).
    names: Vec<String>,
}

impl Regexp {
    /// Go's `regexp.Compile`.
    pub fn compile(expr: &str) -> Result<Regexp, SyntaxError> {
        let t = translate(expr)?;
        // The regex crate's parser and compiler recurse on the nesting of
        // the expression, which Go limits to about 1000 levels.
        let built = stacker::grow(64 << 20, || {
            regex::RegexBuilder::new(&t.rust)
                .nest_limit(8 * MAX_HEIGHT)
                .size_limit(256 << 20)
                .build()
        });
        let re = built.map_err(|err| match err {
            regex::Error::CompiledTooBig(_) => SyntaxError::new(ErrorCode::Large, expr),
            regex::Error::Syntax(msg) if msg.contains("nest limit") => {
                SyntaxError::new(ErrorCode::NestingDepth, expr)
            }
            _ => SyntaxError::new(ErrorCode::InternalError, expr),
        })?;
        Ok(Regexp {
            re,
            expr: expr.to_string(),
            names: t.names,
        })
    }

    /// The source text (Go's `String`).
    pub fn as_str(&self) -> &str {
        &self.expr
    }

    /// The number of capture groups (Go's `NumSubexp`).
    pub fn num_subexp(&self) -> usize {
        self.names.len() - 1
    }

    /// Go's `FindAllStringIndex`: the start and end of each successive
    /// match.
    pub fn find_all(&self, s: &str) -> Vec<(usize, usize)> {
        self.re.find_iter(s).map(|m| (m.start(), m.end())).collect()
    }

    /// Go's `MatchString`.
    pub fn is_match(&self, s: &str) -> bool {
        self.re.is_match(s)
    }

    /// Go's `FindStringSubmatchIndex`: the start and end of the match and
    /// of each group, or `None` for a group that didn't participate, or
    /// `None` if there's no match.
    pub fn find_submatch_index(&self, s: &str) -> Option<Vec<Option<(usize, usize)>>> {
        let caps = self.re.captures(s)?;
        Some(
            (0..self.names.len())
                .map(|i| caps.get(i).map(|m| (m.start(), m.end())))
                .collect(),
        )
    }

    /// Go's `FindStringSubmatch`: the text of the match and of each group
    /// ("" for a group that didn't participate), or `None`.
    pub fn find_submatch<'s>(&self, s: &'s str) -> Option<Vec<&'s str>> {
        let caps = self.re.captures(s)?;
        Some(
            (0..self.names.len())
                .map(|i| caps.get(i).map_or("", |m| m.as_str()))
                .collect(),
        )
    }

    /// Go's `ReplaceAllString`: `src` with each match replaced by `repl`,
    /// in which `$1`, `${1}`, `$name` and `${name}` stand for the text of a
    /// group and `$$` for `$`.
    pub fn replace_all(&self, src: &str, repl: &str) -> String {
        let mut out = String::new();
        let mut last = 0;
        for caps in self.re.captures_iter(src) {
            let m = caps.get(0).expect("group 0");
            out.push_str(&src[last..m.start()]);
            self.expand(&mut out, repl, src, &caps);
            last = m.end();
        }
        out.push_str(&src[last..]);
        out
    }

    /// Go's `Regexp.expand`.
    fn expand(&self, dst: &mut String, mut template: &str, src: &str, caps: &regex::Captures) {
        let group = |i: usize| caps.get(i).map(|m| &src[m.start()..m.end()]);
        while let Some(k) = template.find('$') {
            dst.push_str(&template[..k]);
            template = &template[k + 1..];
            if let Some(rest) = template.strip_prefix('$') {
                dst.push('$');
                template = rest;
                continue;
            }
            let Some((name, num, rest)) = extract(template) else {
                // Malformed; treat $ as raw text.
                dst.push('$');
                continue;
            };
            template = rest;
            match num {
                Some(num) => {
                    if num < self.names.len()
                        && let Some(s) = group(num)
                    {
                        dst.push_str(s);
                    }
                }
                None => {
                    for (i, n) in self.names.iter().enumerate() {
                        if n == name
                            && let Some(s) = group(i)
                        {
                            dst.push_str(s);
                            break;
                        }
                    }
                }
            }
        }
        dst.push_str(template);
    }
}

/// Go's `extract`: the name and number (if it's a number) of the group
/// that a `$` reference at the start of `s` refers to, and the rest of `s`.
fn extract(s: &str) -> Option<(&str, Option<usize>, &str)> {
    let (brace, s) = match s.strip_prefix('{') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let i = s
        .find(|c: char| !gounicode::is_letter(c) && !gounicode::is_digit(c) && c != '_')
        .unwrap_or(s.len());
    if i == 0 {
        return None;
    }
    let name = &s[..i];
    let mut rest = &s[i..];
    if brace {
        rest = rest.strip_prefix('}')?;
    }
    let mut num: Option<usize> = Some(0);
    for c in name.bytes() {
        num = match num {
            Some(n) if c.is_ascii_digit() && n < 100_000_000 => {
                Some(n * 10 + usize::from(c - b'0'))
            }
            _ => None,
        };
        if num.is_none() {
            break;
        }
    }
    // Disallow leading zeros.
    if name.len() > 1 && name.starts_with('0') {
        num = None;
    }
    Some((name, num, rest))
}

/// Go's `maxHeight`, the limit on the height of a parse tree.
const MAX_HEIGHT: u32 = 1000;

/// Go's limit on repeat counts.
const MAX_REPEAT: u32 = 1000;

/// A Go pattern translated for the `regex` crate.
pub(crate) struct Translated {
    /// The pattern for the `regex` crate.
    pub rust: String,
    /// The group names (see [`Regexp`]).
    pub names: Vec<String>,
}

/// Parses `expr` as Go's `syntax.Parse` does with Go's `regexp.Compile`
/// flags (`Perl`), translating it for the `regex` crate.
pub(crate) fn translate(expr: &str) -> Result<Translated, SyntaxError> {
    Parser {
        whole: expr,
        stack: Vec::new(),
        flags: Flags::default(),
        names: vec![String::new()],
    }
    .parse()
}

/// The flags Go's parser changes as it goes.  OneLine is `!multiline`.
#[derive(Clone, Copy, Default, PartialEq)]
struct Flags {
    fold: bool,
    multiline: bool,
    dotnl: bool,
    nongreedy: bool,
}

impl Flags {
    /// The `regex` crate's flag group setting `m` and `s` as these flags
    /// do (`U` is applied to each repetition instead, and `i` to each
    /// literal and class).
    fn rust(self) -> String {
        let mut on = String::new();
        let mut off = String::new();
        for (set, c) in [(self.multiline, 'm'), (self.dotnl, 's')] {
            if set {
                on.push(c);
            } else {
                off.push(c);
            }
        }
        if off.is_empty() {
            format!("(?{on})")
        } else {
            format!("(?{on}-{off})")
        }
    }
}

/// An element of the parse stack (Go's stack of `Regexp`s, with Go's
/// pseudo-ops `opLeftParen` and `opVerticalBar`, plus flag groups, which
/// Go applies to the parser rather than the stack).
enum Item {
    Atom {
        text: String,
        height: u32,
        /// The largest product of repeat counts on a path through the
        /// atom (see Go's `repeatIsValid`).
        prod: u32,
    },
    Paren {
        cap: bool,
        saved: Flags,
        prefix: String,
    },
    Bar,
    Flag(String),
}

struct Parser<'a> {
    whole: &'a str,
    stack: Vec<Item>,
    flags: Flags,
    names: Vec<String>,
}

/// Go's `nextRune` (strings here are valid UTF-8): the first character of
/// `s` and its length, or U+FFFD and 0 if `s` is empty, as Go's
/// `utf8.DecodeRuneInString`.
fn next_rune(s: &str) -> (u32, usize) {
    match s.chars().next() {
        Some(c) => (c as u32, c.len_utf8()),
        None => (0xFFFD, 0),
    }
}

fn unhex(c: u32) -> Option<u32> {
    char::from_u32(c)?.to_digit(16)
}

fn is_alnum(c: u32) -> bool {
    char::from_u32(c).is_some_and(|c| c.is_ascii_alphanumeric())
}

/// A class that matches nothing.
const NOTHING: &str = r"[^\x{0}-\x{10FFFF}]";

/// A set of code points as Go's parser keeps one: a list of ranges.
type Class = Vec<(u32, u32)>;

/// Go's `cleanClass`: sorts the ranges and merges overlapping and
/// abutting ones.
fn clean_class(mut c: Class) -> Class {
    c.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Class = Vec::with_capacity(c.len());
    for (lo, hi) in c {
        match out.last_mut() {
            Some(last) if lo <= last.1 + 1 => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// Go's `negateClass` (of a clean class).
fn negate_class(c: &[(u32, u32)]) -> Class {
    let mut out = Vec::with_capacity(c.len() + 1);
    let mut next = 0;
    for &(lo, hi) in c {
        if next < lo {
            out.push((next, lo - 1));
        }
        next = hi + 1;
    }
    if next <= MAX_RUNE {
        out.push((next, MAX_RUNE));
    }
    out
}

/// Go's `appendFoldedRange`: appends `lo`-`hi` and the case-fold orbits of
/// its code points to `c`.
fn append_folded_range(c: &mut Class, lo: u32, hi: u32) {
    c.push((lo, hi));
    gounicode::for_each_folding(lo, hi, |r| {
        let mut f = gounicode::simple_fold(r);
        while f != r {
            if !(lo..=hi).contains(&f) {
                c.push((f, f));
            }
            f = gounicode::simple_fold(f);
        }
    });
}

/// Go's `appendFoldedClass` (into a new class).
fn fold_class(c: &[(u32, u32)]) -> Class {
    let mut out = Vec::with_capacity(c.len());
    for &(lo, hi) in c {
        append_folded_range(&mut out, lo, hi);
    }
    clean_class(out)
}

/// A clean class for the `regex` crate.  Surrogates, which Go's parser
/// accepts but which can't occur in valid UTF-8, are dropped.
fn render_class(c: &[(u32, u32)]) -> String {
    let mut out = String::from("[");
    for &(lo, hi) in c {
        for (lo, hi) in [(lo, hi.min(0xD7FF)), (lo.max(0xE000), hi)] {
            if lo > hi {
                continue;
            }
            if lo == hi {
                out.push_str(&format!("\\x{{{lo:X}}}"));
            } else {
                out.push_str(&format!("\\x{{{lo:X}}}-\\x{{{hi:X}}}"));
            }
        }
    }
    if out.len() == 1 {
        return NOTHING.to_string();
    }
    out.push(']');
    out
}

/// A literal character for the `regex` crate.
fn lit(c: u32) -> String {
    match char::from_u32(c) {
        Some(ch) if ch.is_ascii_alphanumeric() => ch.to_string(),
        Some(_) => format!("\\x{{{c:X}}}"),
        // A surrogate, which Go's parser accepts but which matches nothing
        // in valid UTF-8.
        None => NOTHING.to_string(),
    }
}

impl Parser<'_> {
    fn err(&self, code: ErrorCode, expr: &str) -> SyntaxError {
        SyntaxError::new(code, expr)
    }

    /// Go's `literal`: `c`, or its case-fold orbit under `(?i)`.
    fn literal(&mut self, c: u32) {
        let text = if self.flags.fold && gounicode::simple_fold(c) != c {
            render_class(&fold_class(&[(c, c)]))
        } else {
            lit(c)
        };
        self.push_atom(text);
    }

    /// Go's `appendGroup`: the code points of a Perl or POSIX class,
    /// folded under `(?i)`.
    fn group(&self, (negate, class): Group) -> Class {
        let class = if self.flags.fold {
            fold_class(class)
        } else {
            class.to_vec()
        };
        if negate { negate_class(&class) } else { class }
    }

    fn push_atom(&mut self, text: String) {
        self.stack.push(Item::Atom {
            text,
            height: 1,
            prod: 0,
        });
    }

    fn parse(mut self) -> Result<Translated, SyntaxError> {
        let whole = self.whole;
        let mut pos = 0;
        // The text from the start of the last repetition operator (Go's
        // lastRepeat), as a position in whole.
        let mut last_repeat: Option<usize> = None;
        while pos < whole.len() {
            let t = &whole[pos..];
            let mut repeat = None;
            match t.as_bytes()[0] {
                b'(' => {
                    if t.len() >= 2 && t.as_bytes()[1] == b'?' {
                        pos += self.parse_perl_flags(t)?;
                    } else {
                        self.names.push(String::new());
                        self.stack.push(Item::Paren {
                            cap: true,
                            saved: self.flags,
                            prefix: String::new(),
                        });
                        pos += 1;
                    }
                }
                b'|' => {
                    self.stack.push(Item::Bar);
                    pos += 1;
                }
                b')' => {
                    self.parse_right_paren()?;
                    pos += 1;
                }
                b'^' | b'$' | b'.' => {
                    self.push_atom((t.as_bytes()[0] as char).to_string());
                    pos += 1;
                }
                b'[' => pos += self.parse_class(t)?,
                b'*' | b'+' | b'?' => {
                    let op = (t.as_bytes()[0] as char).to_string();
                    let after = self.repeat(&op, None, pos, pos + 1, last_repeat)?;
                    repeat = Some(pos);
                    pos = after;
                }
                b'{' => match parse_repeat(t) {
                    None => {
                        // If the repeat cannot be parsed, { is a literal.
                        self.literal('{' as u32);
                        pos += 1;
                    }
                    Some((min, max, n)) => {
                        let after = pos + n;
                        if min < 0
                            || min > MAX_REPEAT as i64
                            || max > MAX_REPEAT as i64
                            || (max >= 0 && min > max)
                        {
                            return Err(self.err(ErrorCode::InvalidRepeatSize, &whole[pos..after]));
                        }
                        let op = if max == min {
                            format!("{{{min}}}")
                        } else if max < 0 {
                            format!("{{{min},}}")
                        } else {
                            format!("{{{min},{max}}}")
                        };
                        let after = self.repeat(&op, Some((min, max)), pos, after, last_repeat)?;
                        repeat = Some(pos);
                        pos = after;
                    }
                },
                b'\\' => pos += self.parse_backslash(t)?,
                _ => {
                    let (c, n) = next_rune(t);
                    self.literal(c);
                    pos += n;
                }
            }
            last_repeat = repeat;
        }
        if self
            .stack
            .iter()
            .any(|item| matches!(item, Item::Paren { .. }))
        {
            return Err(self.err(ErrorCode::MissingParen, whole));
        }
        let (rust, height, _) = collapse(std::mem::take(&mut self.stack));
        if height > MAX_HEIGHT {
            return Err(self.err(ErrorCode::NestingDepth, whole));
        }
        Ok(Translated {
            rust,
            names: self.names,
        })
    }

    /// Go's `parsePerlFlags`: returns the length of `t` consumed.
    fn parse_perl_flags(&mut self, t: &str) -> Result<usize, SyntaxError> {
        let b = t.as_bytes();
        let starts_with_p = t.len() > 4 && b[2] == b'P' && b[3] == b'<';
        let starts_with_name = t.len() > 3 && b[2] == b'<';
        if starts_with_p || starts_with_name {
            let start = if starts_with_name { 3 } else { 4 };
            let Some(end) = t.find('>') else {
                return Err(self.err(ErrorCode::InvalidNamedCapture, t));
            };
            let capture = &t[..end + 1];
            let name = &t[start..end];
            if name.is_empty() || !name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()) {
                return Err(self.err(ErrorCode::InvalidNamedCapture, capture));
            }
            self.names.push(name.to_string());
            self.stack.push(Item::Paren {
                cap: true,
                saved: self.flags,
                prefix: String::new(),
            });
            return Ok(end + 1);
        }
        // Non-capturing group.  Might also twiddle Perl flags.
        let mut pos = 2;
        let mut flags = self.flags;
        let mut negate = false;
        let mut saw_flag = false;
        while pos < t.len() {
            let (c, n) = next_rune(&t[pos..]);
            pos += n;
            let on = !negate;
            match char::from_u32(c).unwrap_or('\u{FFFD}') {
                'i' => {
                    flags.fold = on;
                    saw_flag = true;
                }
                'm' => {
                    flags.multiline = on;
                    saw_flag = true;
                }
                's' => {
                    flags.dotnl = on;
                    saw_flag = true;
                }
                'U' => {
                    flags.nongreedy = on;
                    saw_flag = true;
                }
                '-' => {
                    if negate {
                        break;
                    }
                    negate = true;
                    saw_flag = false;
                }
                c @ (':' | ')') => {
                    if negate && !saw_flag {
                        break;
                    }
                    if c == ':' {
                        // Open a new group.
                        let prefix = if flags == self.flags {
                            String::new()
                        } else {
                            flags.rust()
                        };
                        self.stack.push(Item::Paren {
                            cap: false,
                            saved: self.flags,
                            prefix,
                        });
                    } else {
                        self.stack.push(Item::Flag(flags.rust()));
                    }
                    self.flags = flags;
                    return Ok(pos);
                }
                _ => break,
            }
        }
        Err(self.err(ErrorCode::InvalidPerlOp, &t[..pos]))
    }

    /// Go's `parseRightParen`.
    fn parse_right_paren(&mut self) -> Result<(), SyntaxError> {
        let Some(k) = self
            .stack
            .iter()
            .rposition(|item| matches!(item, Item::Paren { .. }))
        else {
            return Err(self.err(ErrorCode::UnexpectedParen, self.whole));
        };
        let items = self.stack.split_off(k + 1);
        let Some(Item::Paren { cap, saved, prefix }) = self.stack.pop() else {
            unreachable!("paren");
        };
        // Restore flags at time of paren.
        self.flags = saved;
        let single = items.len() == 1 && matches!(items[0], Item::Atom { .. });
        let (inner, mut height, prod) = collapse(items);
        let text = if cap {
            height += 1;
            format!("({inner})")
        } else if prefix.is_empty() && single {
            inner
        } else {
            format!("(?:{prefix}{inner})")
        };
        self.stack.push(Item::Atom { text, height, prod });
        Ok(())
    }

    /// Go's `repeat`: applies the repetition operator `op` (counts
    /// `counts` for a `{...}` operator) at `before` and ending at `after`
    /// to the atom on top of the stack, returning the end of the operator
    /// including a `?` that makes it non-greedy.
    fn repeat(
        &mut self,
        op: &str,
        counts: Option<(i64, i64)>,
        before: usize,
        mut after: usize,
        last_repeat: Option<usize>,
    ) -> Result<usize, SyntaxError> {
        let whole = self.whole;
        let mut nongreedy = self.flags.nongreedy;
        if whole.as_bytes().get(after) == Some(&b'?') {
            after += 1;
            nongreedy = !nongreedy;
        }
        if let Some(last) = last_repeat {
            // In Perl it is not allowed to stack repetition operators.
            return Err(self.err(ErrorCode::InvalidRepeatOp, &whole[last..after]));
        }
        let top = self
            .stack
            .iter_mut()
            .rev()
            .find(|item| !matches!(item, Item::Flag(_)));
        let Some(Item::Atom { text, height, prod }) = top else {
            return Err(self.err(ErrorCode::MissingRepeatArgument, &whole[before..after]));
        };
        if let Some((min, max)) = counts {
            let m = if max < 0 { min } else { max } as u32;
            *prod = if m == 0 {
                0
            } else {
                m.saturating_mul((*prod).max(1))
            };
            if (min >= 2 || max >= 2) && *prod > MAX_REPEAT {
                return Err(SyntaxError::new(
                    ErrorCode::InvalidRepeatSize,
                    &whole[before..after],
                ));
            }
        }
        let lazy = if nongreedy { "?" } else { "" };
        *text = format!("(?:{text}){op}{lazy}");
        *height += 1;
        if *height > MAX_HEIGHT {
            return Err(SyntaxError::new(ErrorCode::NestingDepth, whole));
        }
        Ok(after)
    }

    /// Parses an escape outside a class, returning the length consumed.
    fn parse_backslash(&mut self, t: &str) -> Result<usize, SyntaxError> {
        let b = t.as_bytes();
        if b.len() >= 2 {
            let atom = match b[1] {
                b'A' => Some(r"\A"),
                b'b' => Some(r"(?-u:\b)"),
                b'B' => Some(r"(?-u:\B)"),
                b'z' => Some(r"\z"),
                b'C' => return Err(self.err(ErrorCode::InvalidEscape, &t[..2])),
                b'Q' => {
                    // \Q ... \E: the ... is always literals.
                    let rest = &t[2..];
                    let (lit_text, n) = match rest.find(r"\E") {
                        Some(k) => (&rest[..k], 2 + k + 2),
                        None => (rest, t.len()),
                    };
                    for c in lit_text.chars() {
                        self.literal(c as u32);
                    }
                    return Ok(n);
                }
                _ => None,
            };
            if let Some(atom) = atom {
                self.push_atom(atom.to_string());
                return Ok(2);
            }
        }
        if let Some((class, n)) = self.parse_unicode_class(t)? {
            self.push_atom(render_class(&clean_class(class)));
            return Ok(n);
        }
        if let Some(group) = perl_group(t) {
            let class = clean_class(self.group(group));
            self.push_atom(render_class(&class));
            return Ok(2);
        }
        let (c, n) = self.parse_escape(t)?;
        self.literal(c);
        Ok(n)
    }

    /// Go's `parseEscape`: the character an escape at the start of `s`
    /// stands for and the length of the escape.
    fn parse_escape(&self, s: &str) -> Result<(u32, usize), SyntaxError> {
        let mut pos = 1;
        if s.len() == 1 {
            return Err(self.err(ErrorCode::TrailingBackslash, ""));
        }
        let (c, n) = next_rune(&s[pos..]);
        pos += n;
        let digit = |pos: usize| s.as_bytes().get(pos).filter(|b| (b'0'..=b'7').contains(b));
        let invalid = |pos: usize| Err(SyntaxError::new(ErrorCode::InvalidEscape, &s[..pos]));
        match char::from_u32(c).unwrap_or('\u{FFFD}') {
            '1'..='7' | '0' => {
                // A single non-zero digit is a backreference; not supported.
                if c != '0' as u32 && digit(pos).is_none() {
                    return invalid(pos);
                }
                // Consume up to three octal digits; already have one.
                let mut r = c - '0' as u32;
                for _ in 1..3 {
                    let Some(d) = digit(pos) else { break };
                    r = r * 8 + u32::from(d - b'0');
                    pos += 1;
                }
                Ok((r, pos))
            }
            'x' => {
                if pos == s.len() {
                    return invalid(pos);
                }
                let (c, n) = next_rune(&s[pos..]);
                pos += n;
                if c == '{' as u32 {
                    // Any number of digits in braces.
                    let mut nhex = 0;
                    let mut r: u32 = 0;
                    loop {
                        if pos == s.len() {
                            return invalid(pos);
                        }
                        let (c, n) = next_rune(&s[pos..]);
                        pos += n;
                        if c == '}' as u32 {
                            break;
                        }
                        let Some(v) = unhex(c) else {
                            return invalid(pos);
                        };
                        r = r * 16 + v;
                        if r > 0x10FFFF {
                            return invalid(pos);
                        }
                        nhex += 1;
                    }
                    if nhex == 0 {
                        return invalid(pos);
                    }
                    return Ok((r, pos));
                }
                // Easy case: two hex digits.
                let x = unhex(c);
                let (c, n) = next_rune(&s[pos..]);
                pos += n;
                match (x, unhex(c)) {
                    (Some(x), Some(y)) => Ok((x * 16 + y, pos)),
                    _ => invalid(pos),
                }
            }
            'a' => Ok((7, pos)),
            'f' => Ok((12, pos)),
            'n' => Ok((10, pos)),
            'r' => Ok((13, pos)),
            't' => Ok((9, pos)),
            'v' => Ok((11, pos)),
            _ => {
                if c < 0x80 && !is_alnum(c) {
                    // Escaped non-word characters are always themselves.
                    return Ok((c, pos));
                }
                invalid(pos)
            }
        }
    }

    /// Go's `parseUnicodeClass`: the code points of a `\p` or `\P` class
    /// at the start of `s` and its length, or `None` if `s` doesn't start
    /// with one.
    fn parse_unicode_class(&self, s: &str) -> Result<Option<(Class, usize)>, SyntaxError> {
        let b = s.as_bytes();
        if b.len() < 2 || b[0] != b'\\' || (b[1] != b'p' && b[1] != b'P') {
            return Ok(None);
        }
        let mut negate = b[1] == b'P';
        let (c, n) = next_rune(&s[2..]);
        let (seq, mut name) = if c != '{' as u32 {
            // Single-letter name.
            (&s[..2 + n], &s[2..2 + n])
        } else {
            // Name is in braces.
            let Some(end) = s.find('}') else {
                return Err(self.err(ErrorCode::InvalidCharRange, s));
            };
            (&s[..end + 1], &s[3..end])
        };
        // Group can have leading negation too.
        if let Some(rest) = name.strip_prefix('^') {
            negate = !negate;
            name = rest;
        }
        let Some((table, fold, tnegate)) = gounicode::unicode_class(&canonical_name(name)) else {
            return Err(self.err(ErrorCode::InvalidCharRange, seq));
        };
        let mut class = gounicode::table_ranges(table);
        if self.flags.fold && fold {
            class = fold_class(&class);
        }
        if negate != tnegate {
            class = negate_class(&class);
        }
        Ok(Some((class, seq.len())))
    }

    /// Go's `parseClass`: returns the length of `s` consumed.
    fn parse_class(&mut self, s: &str) -> Result<usize, SyntaxError> {
        let mut pos = 1;
        // Go's Perl flags include ClassNL, so a negated class can match
        // a newline.
        let negate = s.as_bytes().get(1) == Some(&b'^');
        if negate {
            pos += 1;
        }
        let mut class = Class::new();
        let mut first = true;
        loop {
            let t = &s[pos..];
            if !t.is_empty() && t.as_bytes()[0] == b']' && !first {
                break;
            }
            first = false;
            // Look for POSIX [:alnum:] etc.
            if t.len() > 2
                && t.starts_with("[:")
                && let Some(i) = t[2..].find(":]")
            {
                let name = &t[..i + 4];
                let Some(group) = posix_group(name) else {
                    return Err(self.err(ErrorCode::InvalidCharRange, name));
                };
                class.extend(self.group(group));
                pos += name.len();
                continue;
            }
            // Look for Unicode character group like \p{Han}.
            if let Some((c, n)) = self.parse_unicode_class(t)? {
                class.extend(c);
                pos += n;
                continue;
            }
            // Look for Perl character class symbols.
            if let Some(group) = perl_group(t) {
                class.extend(self.group(group));
                pos += 2;
                continue;
            }
            // Single character or simple range.
            let (lo, n) = self.parse_class_char(t, s)?;
            let mut hi = lo;
            let mut n = n;
            let rest = &t[n..];
            // [a-] means (a|-) so check for final ].
            if rest.len() >= 2 && rest.as_bytes()[0] == b'-' && rest.as_bytes()[1] != b']' {
                let (c, m) = self.parse_class_char(&rest[1..], s)?;
                hi = c;
                n += 1 + m;
                if hi < lo {
                    return Err(self.err(ErrorCode::InvalidCharRange, &t[..n]));
                }
            }
            if self.flags.fold {
                append_folded_range(&mut class, lo, hi);
            } else {
                class.push((lo, hi));
            }
            pos += n;
        }
        let mut class = clean_class(class);
        if negate {
            class = negate_class(&class);
        }
        self.push_atom(render_class(&class));
        Ok(pos + 1)
    }

    /// Go's `parseClassChar`.
    fn parse_class_char(&self, s: &str, whole_class: &str) -> Result<(u32, usize), SyntaxError> {
        if s.is_empty() {
            return Err(self.err(ErrorCode::MissingBracket, whole_class));
        }
        if s.as_bytes()[0] == b'\\' {
            return self.parse_escape(s);
        }
        Ok(next_rune(s))
    }
}

/// Joins the items of a group (or the whole expression), returning its
/// text, height and repeat product.
fn collapse(items: Vec<Item>) -> (String, u32, u32) {
    let mut text = String::new();
    let mut height = 0;
    let mut prod = 0;
    let mut atoms = 0;
    let mut bars = false;
    for item in items {
        match item {
            Item::Atom {
                text: t,
                height: h,
                prod: p,
            } => {
                text.push_str(&t);
                height = height.max(h);
                prod = prod.max(p);
                atoms += 1;
            }
            Item::Bar => {
                text.push('|');
                bars = true;
            }
            Item::Flag(t) => text.push_str(&t),
            Item::Paren { .. } => unreachable!("paren in group"),
        }
    }
    if atoms > 1 {
        height += 1;
    }
    if bars {
        height += 1;
    }
    (text, height, prod)
}

/// Go's `parseRepeat`: the counts of a `{min,max}` at the start of `s`
/// (max is -1 for `{min,}`, and min is -1 if a count is too big) and its
/// length.
fn parse_repeat(s: &str) -> Option<(i64, i64, usize)> {
    let b = s.as_bytes();
    let mut pos = 1;
    let (mut min, n) = parse_int(&b[pos..])?;
    pos += n;
    let max;
    if *b.get(pos)? == b',' {
        pos += 1;
        if *b.get(pos)? == b'}' {
            max = -1;
        } else {
            let (m, n) = parse_int(&b[pos..])?;
            pos += n;
            max = m;
            if max < 0 {
                // parse_int found too big a number.
                min = -1;
            }
        }
    } else {
        max = min;
    }
    if *b.get(pos)? != b'}' {
        return None;
    }
    Some((min, max, pos + 1))
}

/// Go's `parseInt`: a decimal number at the start of `b` without leading
/// zeros (-1 if it's too big) and its length.
fn parse_int(b: &[u8]) -> Option<(i64, usize)> {
    if b.first().is_none_or(|c| !c.is_ascii_digit()) {
        return None;
    }
    // Disallow leading zeros.
    if b.len() >= 2 && b[0] == b'0' && b[1].is_ascii_digit() {
        return None;
    }
    let n = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let mut v: i64 = 0;
    for &c in &b[..n] {
        if v >= 100_000_000 {
            v = -1;
            break;
        }
        v = v * 10 + i64::from(c - b'0');
    }
    Some((v, n))
}

/// A Perl or POSIX class (Go's `charGroup`): whether it's negated and
/// its code points.
type Group = (bool, &'static [(u32, u32)]);

/// Go's `perlGroup`: the Perl class escape at the start of `s`.
fn perl_group(s: &str) -> Option<Group> {
    const DIGIT: &[(u32, u32)] = &[(0x30, 0x39)];
    const SPACE: &[(u32, u32)] = &[(0x9, 0xA), (0xC, 0xD), (0x20, 0x20)];
    const WORD: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];
    let b = s.as_bytes();
    if b.len() < 2 || b[0] != b'\\' {
        return None;
    }
    Some(match b[1] {
        b'd' => (false, DIGIT),
        b'D' => (true, DIGIT),
        b's' => (false, SPACE),
        b'S' => (true, SPACE),
        b'w' => (false, WORD),
        b'W' => (true, WORD),
        _ => return None,
    })
}

/// Go's `posixGroup`: the POSIX class `name` (e.g., `[:^alpha:]`).
fn posix_group(name: &str) -> Option<Group> {
    let inner = name.strip_prefix("[:")?.strip_suffix(":]")?;
    let (negate, inner) = match inner.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, inner),
    };
    let class: &'static [(u32, u32)] = match inner {
        "alnum" => &[(0x30, 0x39), (0x41, 0x5A), (0x61, 0x7A)],
        "alpha" => &[(0x41, 0x5A), (0x61, 0x7A)],
        "ascii" => &[(0x0, 0x7F)],
        "blank" => &[(0x9, 0x9), (0x20, 0x20)],
        "cntrl" => &[(0x0, 0x1F), (0x7F, 0x7F)],
        "digit" => &[(0x30, 0x39)],
        "graph" => &[(0x21, 0x7E)],
        "lower" => &[(0x61, 0x7A)],
        "print" => &[(0x20, 0x7E)],
        "punct" => &[(0x21, 0x2F), (0x3A, 0x40), (0x5B, 0x60), (0x7B, 0x7E)],
        "space" => &[(0x9, 0xD), (0x20, 0x20)],
        "upper" => &[(0x41, 0x5A)],
        "word" => &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)],
        "xdigit" => &[(0x30, 0x39), (0x41, 0x46), (0x61, 0x66)],
        _ => return None,
    };
    Some((negate, class))
}

/// Go's `canonicalName`: a leading uppercase letter, then lowercase
/// letters, without underscores, spaces, and hyphens.
fn canonical_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut first = true;
    for c in name.chars() {
        match c {
            '_' | '-' | ' ' => {}
            c if first => {
                out.push(c.to_ascii_uppercase());
                first = false;
            }
            c => out.push(c.to_ascii_lowercase()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(expr: &str) -> String {
        match Regexp::compile(expr) {
            Ok(_) => "<nil>".to_string(),
            Err(err) => err.to_string(),
        }
    }

    /// Errors as Go 1.27's regexp.Compile reports them.
    #[test]
    fn errors() {
        for (expr, want) in [
            (
                "a**",
                "error parsing regexp: invalid nested repetition operator: `**`",
            ),
            (
                "a*?*",
                "error parsing regexp: invalid nested repetition operator: `*?*`",
            ),
            (
                "*",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            (
                "(*)",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            (
                "a|*",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            (
                "x{1001}",
                "error parsing regexp: invalid repeat count: `{1001}`",
            ),
            (
                "(x{500}){3}",
                "error parsing regexp: invalid repeat count: `{3}`",
            ),
            (
                "(?:a{1000}){1000}",
                "error parsing regexp: invalid repeat count: `{1000}`",
            ),
            (
                r"\xZZ",
                "error parsing regexp: invalid escape sequence: `\\xZZ`",
            ),
            (
                r"\x",
                "error parsing regexp: invalid escape sequence: `\\x`",
            ),
            (
                r"\xA",
                "error parsing regexp: invalid escape sequence: `\\xA`",
            ),
            (
                r"\x{}",
                "error parsing regexp: invalid escape sequence: `\\x{}`",
            ),
            (
                r"\x{110000}",
                "error parsing regexp: invalid escape sequence: `\\x{110000`",
            ),
            (
                "[z-a]",
                "error parsing regexp: invalid character class range: `z-a`",
            ),
            (
                "[a--b]",
                "error parsing regexp: invalid character class range: `a--`",
            ),
            ("[a", "error parsing regexp: missing closing ]: `[a`"),
            (
                "[[:foo:]]",
                "error parsing regexp: invalid character class range: `[:foo:]`",
            ),
            (
                r"\p{Foo}",
                "error parsing regexp: invalid character class range: `\\p{Foo}`",
            ),
            (r"\pZ", "<nil>"),
            (
                r"\p",
                "error parsing regexp: invalid character class range: `\\p`",
            ),
            ("(?P<1a>x)", "<nil>"),
            (
                "(?P<a",
                "error parsing regexp: invalid named capture: `(?P<a`",
            ),
            (
                "(?P<>a)",
                "error parsing regexp: invalid named capture: `(?P<>`",
            ),
            (
                "(?x)",
                "error parsing regexp: invalid or unsupported Perl syntax: `(?x`",
            ),
            (
                "(?i-)",
                "error parsing regexp: invalid or unsupported Perl syntax: `(?i-)`",
            ),
            (
                "(?P=a)",
                "error parsing regexp: invalid or unsupported Perl syntax: `(?P`",
            ),
            (
                r"\8",
                "error parsing regexp: invalid escape sequence: `\\8`",
            ),
            (
                r"\q",
                "error parsing regexp: invalid escape sequence: `\\q`",
            ),
            (
                "\\",
                "error parsing regexp: trailing backslash at end of expression: ``",
            ),
            ("a)", "error parsing regexp: unexpected ): `a)`"),
            ("(a", "error parsing regexp: missing closing ): `(a`"),
            (
                r"\C",
                "error parsing regexp: invalid escape sequence: `\\C`",
            ),
            (
                r"[\b]",
                "error parsing regexp: invalid escape sequence: `\\b`",
            ),
            (
                "x{2}{3}",
                "error parsing regexp: invalid nested repetition operator: `{2}{3}`",
            ),
            (
                "(?i)*",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            ("a(?i)*", "<nil>"),
            ("^*", "<nil>"),
            (r"\p{Old_Italic}", "<nil>"),
            ("[]", "error parsing regexp: missing closing ]: `[]`"),
            ("[^]", "error parsing regexp: missing closing ]: `[^]`"),
            (
                &"(".repeat(999).to_string(),
                "error parsing regexp: missing closing ): `",
            ),
        ] {
            let got = err(expr);
            assert!(got.starts_with(want), "{expr}: got {got}, want {want}");
        }
        let deep = format!("{}{}", "(".repeat(999), ")".repeat(999));
        assert_eq!(err(&deep), "<nil>");
        let deep = format!("{}a{}", "(".repeat(1001), ")".repeat(1001));
        assert!(err(&deep).starts_with("error parsing regexp: expression nests too deeply"));
        let deep = format!("{}a{}", "(?:".repeat(5000), ")".repeat(5000));
        assert_eq!(err(&deep), "<nil>");
        assert_eq!(err(&"a*".repeat(3000)), "<nil>");
        assert_eq!(err(r"\pL{1000}"), "<nil>");
    }

    fn submatch(expr: &str, s: &str) -> Option<Vec<String>> {
        let re = Regexp::compile(expr).unwrap_or_else(|err| panic!("{expr}: {err}"));
        re.find_submatch(s)
            .map(|m| m.into_iter().map(str::to_string).collect())
    }

    /// Matches as Go's FindStringSubmatch finds them.
    #[test]
    fn matches() {
        for (expr, s, want) in [
            ("(a)|(b)", "b", Some(vec!["b", "", "b"])),
            (r"\d+", "x١23", Some(vec!["23"])),
            (r"\w+", "héllo", Some(vec!["h"])),
            (r"\s", "\u{b}", None),
            (r"[[:alpha:]]+", "abc1", Some(vec!["abc"])),
            (r"\pL+", "héllo1", Some(vec!["héllo"])),
            (r"\p{Greek}+", "αβγ", Some(vec!["αβγ"])),
            (r"\p{^Greek}+", "aαβγ", Some(vec!["a"])),
            (r"\Q.*\E", "a.*b", Some(vec![".*"])),
            (r"\Q.*", "a.*b", Some(vec![".*"])),
            ("a{,2}", "a{,2}", Some(vec!["a{,2}"])),
            (r"\<", "<", Some(vec!["<"])),
            ("[[]", "[", Some(vec!["["])),
            ("[]a]+", "]a", Some(vec!["]a"])),
            ("[a&&b]", "&", Some(vec!["&"])),
            ("[+--]+", "+,-", Some(vec!["+,-"])),
            ("[a~~b]", "~", Some(vec!["~"])),
            (r"\101", "A", Some(vec!["A"])),
            (r"\0", "\0", Some(vec!["\0"])),
            (r"\x41\x{42}", "AB", Some(vec!["AB"])),
            ("a(?i)*", "aaa", Some(vec!["aaa"])),
            ("^*x", "x", Some(vec!["x"])),
            ("(?U)a+", "aaa", Some(vec!["a"])),
            ("(?U)a+?", "aaa", Some(vec!["aaa"])),
            ("(?U:a+)a", "aaa", Some(vec!["aa"])),
            ("(?P<1a>x)", "x", Some(vec!["x", "x"])),
            (r"\bfoo\b", "éfooé", Some(vec!["foo"])),
            ("(?m)^b$", "a\nb\nc", Some(vec!["b"])),
            ("(?s).+", "a\nb", Some(vec!["a\nb"])),
            (".+", "a\nb", Some(vec!["a"])),
            ("[^a]", "\n", Some(vec!["\n"])),
            (r"\x{D800}|b", "b", Some(vec!["b"])),
            (r"[\x{D800}-\x{E000}]", "\u{E000}", Some(vec!["\u{E000}"])),
            (r"[^\x{D800}]", "a", Some(vec!["a"])),
            ("(?i)k", "\u{212A}", Some(vec!["\u{212A}"])),
            ("(?i:a)b", "Ab", Some(vec!["Ab"])),
            ("(?i:a)b", "AB", None),
            ("x*", "", Some(vec![""])),
            ("", "abc", Some(vec![""])),
            (r"\p{Any}", "\u{10FFFF}", Some(vec!["\u{10FFFF}"])),
            (r"\P{Any}", "a", None),
            (r"\p{Cs}", "a", None),
            (r"\p{Lc}", "a", Some(vec!["a"])),
            (r"\p{letter}", "a", Some(vec!["a"])),
            (r"\p{ascii}+", "aé", Some(vec!["a"])),
            (r"[\d\s]+", "1 2x", Some(vec!["1 2"])),
            (r"[^\D]+", "a12", Some(vec!["12"])),
            // Go's Unicode 17 tables, not the regex crate's.
            (r"\p{Lu}", "\u{A7CE}", Some(vec!["\u{A7CE}"])),
            (r"\p{Latin}", "\u{A7CE}", Some(vec!["\u{A7CE}"])),
            (r"\pL", "\u{A7DD}", None),
            (r"\p{Cn}", "\u{A7DD}", Some(vec!["\u{A7DD}"])),
            (r"\p{Assigned}", "\u{A7DD}", None),
            (r"\p{Sidetic}", "\u{10940}", Some(vec!["\u{10940}"])),
            (r"\p{Han}", "\u{31350}", Some(vec!["\u{31350}"])),
            // Go's case folding.
            ("(?i)ɤ", "\u{A7CB}", Some(vec!["\u{A7CB}"])),
            ("(?i)[ɤ]", "\u{A7CB}", Some(vec!["\u{A7CB}"])),
            ("(?i)[^ɤ]", "\u{A7CB}", None),
            (r"(?i)\w", "\u{212A}", Some(vec!["\u{212A}"])),
            (r"(?i)\W", "\u{212A}", None),
            (r"(?i)[^\W]", "\u{17F}", Some(vec!["\u{17F}"])),
            ("(?i)[[:upper:]]", "\u{17F}", Some(vec!["\u{17F}"])),
            (r"(?i)\p{Lu}", "\u{A7CF}", Some(vec!["\u{A7CF}"])),
            (r"(?i)\P{Lu}", "\u{A7CF}", None),
            (r"(?i)\p{ascii}", "\u{212A}", Some(vec!["\u{212A}"])),
            ("(?i)k(?-i)k", "\u{212A}K", None),
            (r"(?i)\Qss\E", "\u{17F}S", Some(vec!["\u{17F}S"])),
        ] {
            let want = want.map(|v| v.into_iter().map(str::to_string).collect::<Vec<_>>());
            assert_eq!(submatch(expr, s), want, "{expr} on {s:?}");
        }
    }

    /// Replacements as Go's ReplaceAllString makes them.
    #[test]
    fn replace() {
        for (expr, s, repl, want) in [
            (
                "(?P<x>b)",
                "abc",
                "[$x][${x}][$1][$1x][$$][$][${1]",
                "a[b][b][b][][$][$][${1]c",
            ),
            ("a*", "baaac", "X", "XbXcX"),
            ("", "abc", "-", "-a-b-c-"),
            ("(?P<n>a)|(?P<n>b)", "aXbX", "<$n>", "<a>X<b>X"),
            (r"\b", "héllo", "|", "|h|é|llo|"),
            ("x*", "aé", "-", "-a-é-"),
            ("a(x*)b", "-ab-axxb-", "$1", "--xx-"),
            ("(a)", "a", "${01}$01", ""),
        ] {
            let re = Regexp::compile(expr).expect("valid");
            assert_eq!(re.replace_all(s, repl), want, "{expr}");
        }
    }

    #[test]
    fn unicode_names() {
        for (name, ..) in gounicode::tables::UNICODE_CLASSES {
            for expr in [format!(r"\p{{{name}}}"), format!(r"(?i)[^\P{{{name}}}]")] {
                let re = Regexp::compile(&expr);
                assert!(re.is_ok(), "{expr}");
            }
        }
    }
}
