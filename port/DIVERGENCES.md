# Divergences from Go

This file records every intended difference between the Rust port and
the Go implementation (pinned at e57d93de1), and every Go bug found
while porting, as PORT.md's "Divergences" section requires.  Each entry
says what differs, why, and where.  Go bugs are fixed in Rust, not in
Go and not copied; a test that compares with Go lists them as expected
differences.

## bitvec: Append after Shorten reads a stale bit (Go bug)

- What: Go's `Bits.Shorten` leaves the bits past the new length set,
  and `Bits.Append(false)` doesn't clear the bit it appends, so the
  stale bit shows through.
  - `NewTrue(10); Shorten(2); Append(false)` gives `111` in Go and
    `110` in Rust.
  - `NewTrue(130); Shorten(65); Append(false); Append(false)` gives
    `TrueCount` 67 in Go and 65 in Rust.
- Why: Rust's `append` writes the bit with `set_to`, which clears as
  well as sets.  Rust's behavior is the correct one.
- Where: `crates/superdb-vector/src/bitvec.rs` (`Bits::append`); Go's
  `vector/bitvec/bits.go`.  Latent in Go: its only caller of `Shorten`
  (`runtime/expr/cast/bool.go`) doesn't `Append` afterwards.  Not yet
  fixed in Go.

## normalize_map uses a stable sort

- What: when a map body has duplicate keys, Rust keeps the first entry
  of each key in input order.  Go sorts with `sort.Slice`, which isn't
  stable, so which duplicate Go keeps is unspecified.
- Why: the result should be deterministic.
- Where: `crates/superdb-vector/src/scode.rs` (`normalize_map`); Go's
  `NormalizeMap` in `complex.go`.

## BytesTable::append on empty offsets

- What: on a table with no offsets, Rust's `append` pushes the leading
  0 before the value's end offset.  Go's `BytesTable.Append` doesn't, so
  appending to a zero-value Go `BytesTable` (nil offsets) misaligns the
  offsets, and its `Len` comes out one short.  Go's
  `NewBytesTableEmpty` starts with the leading 0, so its own callers
  don't hit this.
- Why: a `Default` Rust table must be usable.
- Where: `crates/superdb-vector/src/bytes.rs` (`BytesTable::append`);
  Go's `vector/bytes.go`.

## parser: queries that panic Go's parser are parse errors (Go bug)

- What: Go's generated parser panics on these inputs (a failed type
  assertion in an action), and `super compile` crashes.  Rust reports a
  parse error at the start of the offending action.
  - `sort -r -r` and `top -r -r`: `makeArgMap` returns an error, the
    action returns nil, and `SortOp`/`TopOp` assert it to a map.
  - `? f"x"`: the f-string isn't an `ast.Value`.
  - `values date "2020"`: a double-quoted string isn't `*ast.Primitive`.
  - `? \+foo`, `? \+*`, `? \\foo`, `? \'foo`, `? \-foo`: the head of
    `KeyWord` or `GlobPattern` is a `[]byte`, not a `string`.
  - `aggregate count() with -limit 99999999999999999999`: the limit
    doesn't fit an int, so `UInt` is nil and the action asserts it.
    (`with -limit 99999999999999999999 values 1` is a plain parse error
    in both.)
- Why: crashing is never right, and the rejected inputs are all
  malformed or unsupported.  `parser_corpus.rs` counts these as "Go
  panics" rather than mismatches.
- Where: `crates/superdb-compiler/src/parser/grammar.rs` (calls to
  `go_panic`); Go's `compiler/parser/parser.peg`.

## parser: DISTINCT spelled with U+0130 (Go bug)

- What: `aggregate count(dİstinct x)` (with U+0130, the dotted capital
  I) sets `distinct:true` in Rust and `distinct:false` in Go.  Go's
  case-insensitive keyword match lowers U+0130 to `i` and accepts it,
  but its action then tests the text with `strings.EqualFold(q,
  "distinct")`, which doesn't fold U+0130.
- Why: the keyword matched, so the aggregate is DISTINCT.
- Where: `AggFunc` in `crates/superdb-compiler/src/parser/grammar.rs`
  (test `dotted_capital_i_distinct`); `parser_corpus.rs` expects the
  difference (`expected_ast_difference`).  Go's `parser.peg` line 405.

## parser: nesting is bounded, and the stack grows

- What: Go grows its goroutine stacks, so its parser takes any nesting
  (slowly).  A recursive-descent parser in Rust overflows the thread's
  stack instead, which aborts the process: before this, a release
  build overflowed an 8 MB stack at 4,000 nested parentheses, and a
  2 MB thread (the default for `std::thread::spawn` and tokio's
  workers) at about 930 parentheses or 400 nested `(select`.  Now:
  - Each recursive rule grows the stack when it runs low (`stacker`),
    so the parser never overflows, whatever thread it runs on.
  - Nesting beyond 10,000 levels (`parser::MAX_DEPTH`) is an error,
    `query nested too deeply (over 10000 levels)`, at the position
    where the limit was exceeded.  A level is a recursive rule (an
    expression, type, pipeline or query inside another) or a link of a
    left-deep chain (`a.b.c`, `1+2+3`, `x or y or z`, joins, UNION),
    which nests the chain's first element a level deeper in the AST
    (and each link's element under the links after it), so the depth
    counted is the AST's.  A parenthesized subquery, a query inside
    an expression, takes two, so 4,999 of them nest.  Go accepts these.
  - The AST's `Drop`, `PartialEq` and `Debug`, which recurse through a
    tree, grow the stack too (`crates/superdb-compiler/src/ast/deep.rs`),
    so the deepest tree the parser returns can be handled on a 2 MB
    thread.  (`Clone` shares the tree's nodes, so it doesn't recurse.)
    Only the plain form of `Debug` (`{:?}`) is safe at any depth: the
    alternate form (`{:#?}`) nests a `PadAdapter` per level, as a
    derived `Debug` does, and overflows a 2 MB thread in a debug build
    at about 1,000 levels.  `Marshal` grows the stack, but the
    `superdb::Value` it builds doesn't yet: `Value::typ` recurses, and
    overflows a 2 MB thread in a debug build when marshaling 1,000
    chained ORs.
- Why: a query must never crash the process, and the limit bounds the
  memory and time a query can take.  It's far above any real query's
  nesting; a chain of 10,000 ORs is the likeliest to reach it.
- Where: `Parser::nest`, `Parser::chain` and `Parser::link` in
  `crates/superdb-compiler/src/parser/peg.rs`; tests in
  `tests/parser_limits.rs`.

## parser: time is linear in the nesting, not exponential (Go bug)

- What: where alternatives of Go's grammar begin with the same rule,
  pigeon parses it again for each alternative, so some nestings take
  time exponential in their depth: each level of nested f-strings
  (`values f"{f"{f"{1}"}"}"`) takes about 3.8 times as long as the one
  inside it (10 levels take 166 s in Go), and parenthesized pipelines
  (`values 1 | ((((pass))))`), array types (`<[[[int64]]]>`) and
  record types (`<{a:{a:int64}}>`) each about 2 to 2.7 times, and an
  unclosed `select * from (select * from (` repeated 40 times took
  over four minutes.  Rust parses each in time linear in its depth:
  6,400 nested f-strings in about 30 ms in a release build, and every
  shape in `tests/parser_limits.rs`, closed or not, parses or fails in
  under 100 ms at the depth limit.
- How: the Rust grammar parses a shared prefix once in `BetweenExpr`
  and `ComparisonExpr` (the f-strings), `Type` (folding in
  `TypeUnion` and `TypeList`) and `Tuple` (with the next alternative
  of `Primary`), drops the dead second alternative of
  `SQLQueryOrSetExpr`, and memoizes `LambdaExpr`, which reads ahead
  through all nested parentheses at each level, and the `!Literal`
  of `UnaryPlusOrMinus`, which parses a whole nested f-string at each
  level, and `SQLQuery`, which expressions, pipe operators and table
  expressions each try at every parenthesis of nested ones.  Each
  change is commented in `grammar.rs`.  Reparsing gives the same match
  and records the same failures, so ASTs and error positions are Go's;
  the memo replays the failures and errors that Go's reparse would
  record.  A memo hit takes constant time: the AST's enums hold their
  nodes in `Arc`s, so the memo hands out a clone that shares the tree,
  as Go shares a pointer (see `Parser::memo`).
- Where: `crates/superdb-compiler/src/parser/grammar.rs`,
  `Parser::memo` in `peg.rs`; tests in `tests/parser_limits.rs`.

## parser: input must be UTF-8

- What: Go's parser checks for invalid UTF-8 and reports
  `errInvalidEncoding`.  The Rust parser takes `&str`, so a file of
  invalid UTF-8 is an error when it's read, naming the file, before the
  parser runs.
- Why: Rust strings are UTF-8 by construction.
- Where: `Input::load` in `crates/superdb-compiler/src/srcfiles.rs`.

## parser: expected-token lists aren't tracked

- What: pigeon records the set of expected tokens at the farthest
  failure.  Go's `parser.ParseFiles` discards them and reports only the
  position, so Rust tracks only the position.
- Why: nothing reads them.
- Where: `crates/superdb-compiler/src/parser/peg.rs`.

## srcfiles: a file after one without a final newline is off by one (Go bug)

- What: when `Concat` puts a newline between two inputs (because the
  first doesn't end in whitespace), Go records the second input's
  start at the newline rather than after it.  An error in it reports a
  column one too high and a blank source line:
  `super compile -I a.spq -I b.spq`, with `a.spq` holding `values 1`
  and `b.spq` holding `| ,`, reports column 4 of a blank line in Go and
  column 3 of `| ,` in Rust.
- Why: Rust reports the error where it is.
- Where: `concat` in `crates/superdb-compiler/src/srcfiles.rs` (test
  `separator_doesnt_offset_file`); `files_match_go` in
  `parser_corpus.rs` expects these differences.  Go's
  `compiler/srcfiles/list.go`.

## srcfiles: a cut multibyte character in an error's source line

- What: when the source line an error quotes ends in part of a
  multibyte character, Go prints the raw bytes and Rust prints U+FFFD
  for them.
- Why: a Rust string must be UTF-8.
- Where: `File::line_of_pos` in `crates/superdb-compiler/src/srcfiles.rs`.
