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

## jsonio: sonic misreads top-level strings on 64-byte boundaries (Go bug, fixed in Rust)

- What: Go's JSON reader misreads a top-level string when the bytes
  after its opening quote that are in the read buffer are a multiple
  of 64 long.  Strings inside arrays and records are unaffected.
  - Go rejects valid input when such a string crosses the 512 KiB
    read buffer: a 524,220-byte string, a newline, `"` plus 64 `y`s
    plus `tail"`, a newline, then `1` (so the second string's quote
    and its 64 `y`s end at byte 524288) gives `line 2: invalid JSON
    value` and no values in Go.  Rust reads all three values.
  - Go accepts a final string with no closing quote and drops its
    last byte: `"` followed by 64 `z`s, with no newline, reads as a
    63-byte string.  Rust reports `line 1: invalid JSON value`, as Go
    does for every other length.
- Why: sonic's native `advance_string_default` reads an uninitialized
  `ch` when the buffer ends on a 64-byte block boundary inside the
  string.  The Rust port of the skip FSM doesn't have the bug.
- Where: `crates/superdb-sio/src/sonic/skip.rs`; Go's
  `pkg/jsonskip` (vendored sonic native code).  The interop harness
  generates both cases ("sonic bug: ...").  Not yet fixed in Go.

## jsonio: error line numbers count blank lines twice (Go bug, fixed in Rust)

- What: for an error the parser finds in a value (a duplicate field, a
  bad escape, an out-of-range number), Go reports a line too far by the
  number of newlines before the first value of the value's batch, in
  every batch but the first.  `printf '1\n\n\n{"a":1,"a":2}\n' | super
  -i json -inputcap 1 -s -` says `line 7: duplicate field "a"` (the
  value is on line 4, after three newlines); with the default batch size, where it's in the
  first batch, Go says `line 4`.  Rust reports the value's line.
- Why: Go's `preorderErr` adds the newlines in the batch's bytes to the
  batch's start line, which already counts the newlines before the
  first value when they're in the read buffer (always, after the first
  batch).  Rust starts from the line of the start of the batch's bytes.
- Where: `crates/superdb-sio/src/jsonio/reader.rs` (`preorder_err`) and
  `stream.rs`; Go's `sio/jsonio/reader.go`.  The interop harness
  computes Go's line from Rust's and its own split of the input into
  batches, and expects exactly that ("error line" cases).  Not yet
  fixed in Go.

## jsonio: an error discards its batch's earlier values (Go bug, fixed in Rust)

- What: when a value fails to parse, Go's reader returns the error and
  none of the values before it in the same batch (up to 10240 values
  or 16 MiB): `printf '1 2 {"a":1,"a":2}' | super -i json -s -` prints
  only the error.  Rust returns the values before the error, then the
  error.  With `-json.maps`, the values before the error are a batch of
  their own for map detection.
- Why: Go parses a whole batch before returning any of it.  Other
  readers return the values before an error.
- Where: `crates/superdb-sio/src/jsonio/reader.rs` (`pull`, `build`)
  and `stream.rs`; Go's `sio/jsonio/reader.go` and `stream.go`.  The
  interop harness expects Go to return only the values before the
  error's batch.  Not yet fixed in Go.

## jsonio: invalid UTF-8 in strings becomes U+FFFD when read

- What: Go's JSON reader keeps a string's bytes as they are, invalid
  UTF-8 included, and its SUP writer shows each invalid byte as
  `�`.  Rust replaces each invalid byte with U+FFFD as it reads,
  so the value differs from Go's (SUP shows a real U+FFFD).  JSON
  output is the same because Go's JSON writer makes the same
  replacement.
  Object keys are converted the same way before the duplicate check,
  so keys that differ only in invalid bytes (`{"\xff":1,"\xfe":2}`) are
  an error in Rust (`duplicate field "\xfe"`), where Go keeps them as
  distinct fields (or map keys with `-json.maps`).  Map entries are
  sorted by the converted keys.
- Why: `superdb::Value::String` holds a Rust `String`, which must be
  valid UTF-8, and a record can't have two fields with one name.
- Where: `crates/superdb-sio/src/jsonio/builder.rs` (`to_string`,
  `on_object_key`).

## jsonio: Unicode tables for NFC and the duplicate field message

- What: Go's reader normalizes string values to NFC with
  golang.org/x/text, and quotes field names in `duplicate field`
  errors with `strconv.Quote`, which escapes what `unicode.IsPrint`
  rejects.  Rust uses the `unicode-normalization` crate, whose Unicode
  version can differ from Go's, and approximates `IsPrint` (control,
  non-ASCII space and listed format characters are escaped).  Output
  differs only for code points new in one Unicode version or rare
  format characters.
- Why: the standard library has neither NFC nor Unicode categories.
- Where: `crates/superdb-sio/src/jsonio/builder.rs`,
  `crates/superdb-sio/src/jsonio/mod.rs` (`go_quote`).

## jsonio: named map keys panic in Go's JSON writer (Go bug, fixed in Rust)

- What: Go's JSON writer panics on a map key whose type is a named
  primitive other than string (`map{1::myint:1}`), a named enum or a
  named union.  Rust writes the key as it would the unnamed key: `1`,
  the enum symbol, the untagged decorated value.
- Why: Go's `mapKey` switches on the type's kind, which looks through
  names, then passes the named type to `sup.FormatPrimitive` or
  asserts `*TypeEnum` or `*TypeUnion`.
- Where: `crates/superdb-sio/src/jsonio/writer.rs` (`map_key`); Go's
  `sio/jsonio/writer.go`.  Not yet fixed in Go.

## SUP formats -0.0 as `0.` (Go bug)

- What: `echo -0.0 | super -s -i json -` prints `0.`; `-j` prints
  `-0`.  Found while comparing the JSON reader through SUP.  The Rust
  JSON reader keeps -0.0 and its writer writes `-0`; Rust's SUP
  formatter is superdb's, outside this port.
- Where: Go's `sup` float formatting.  Not yet fixed in Go.
