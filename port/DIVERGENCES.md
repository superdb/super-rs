# Divergences from Go

This file records every intended difference between the Rust port and
the Go implementation (pinned at e57d93de1), and every Go bug found
while porting, as PORT.md's "Divergences" section requires.  Each entry
says what differs, why, and where.  While Go is still open, Go bugs
should also be fixed in Go with a ztest so both sides stay on one spec;
an entry says when that hasn't happened yet.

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

## parser: queries that panic Go's parser are parse errors

- What: Go's generated parser panics on these inputs (a failed type
  assertion in an action), and `super compile` crashes.  Rust reports a
  parse error at the start of the offending action.
  - `sort -r -r` and `top -r -r`: `makeArgMap` returns an error, the
    action returns nil, and `SortOp`/`TopOp` assert it to a map.
  - `? f"x"`: the f-string isn't an `ast.Value`.
  - `values date "2020"`: a double-quoted string isn't `*ast.Primitive`.
  - `? \+foo`, `? \+*`, `? \\foo`: the head of `KeyWord` or
    `GlobPattern` is a `[]byte`, not a `string`.
  - `with -limit 99999999999999999999 ...`: the limit doesn't fit an
    int, so `UInt` is nil and the action asserts it.
- Why: crashing is never right, and the rejected inputs are all
  malformed or unsupported.  The corpus test counts these as "Go
  panics" rather than mismatches.
- Where: `crates/superdb-compiler/src/parser/grammar.rs` (calls to
  `go_panic`); Go's `compiler/parser/parser.peg`.  Not yet fixed in Go.

## parser: input must be UTF-8

- What: Go's parser checks for invalid UTF-8 and reports
  `errInvalidEncoding`.  The Rust parser takes `&str`, so invalid UTF-8
  is rejected when the file is read, before the parser runs.
- Why: Rust strings are UTF-8 by construction.
- Where: `crates/superdb-compiler/src/srcfiles.rs` and `parser/mod.rs`.

## parser: nesting depth is bounded by the stack

- What: the parser recurses on nested expressions.  A release build on
  an 8 MB stack parses 2,000 nested parentheses or arrays and overflows
  the stack at 4,000.  A debug build on a 2 MB test thread overflows at
  about 1,000.  Go grows its goroutine stacks and has no such limit.
- Why: a hand-written recursive-descent port of pigeon's runtime.  A
  depth limit with a parse error, or running the parser on a thread
  with a larger stack, would fix it if real queries ever hit it.
- Where: `crates/superdb-compiler/src/parser/`.

## parser: expected-token lists aren't tracked

- What: pigeon records the set of expected tokens at the farthest
  failure.  Go's `parser.ParseFiles` discards them and reports only the
  position, so Rust tracks only the position.
- Why: nothing reads them.
- Where: `crates/superdb-compiler/src/parser/peg.rs`.

## srcfiles: second file's positions are off by one (Go bug)

- What: when `Concat` inserts a newline between files, it records the
  next file's start at the newline rather than after it.  Errors in
  that file then report a column one too high and a blank source line,
  e.g. `super compile -I a.spq -I b.spq` where `a.spq` lacks a final
  newline.  Rust reproduces this so errors match Go.
- Why: faithful port; the fix belongs in both at once.
- Where: `crates/superdb-compiler/src/srcfiles.rs` (`concat`, test
  `separator_offsets_file`); Go's `compiler/srcfiles/list.go`.  Not
  yet fixed in Go.
