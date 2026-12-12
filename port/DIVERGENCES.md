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

## Types of different contexts compare by their encodings

- What: Go compares types by pointer, so types of two contexts are
  never equal.  Rust compares types of one context by ID, as Go does in
  effect, but types of two contexts by their type-value encodings
  (after a hash check), so `{a:int64}` read by two readers is one type.
- Why: `superdb` values are trees that carry their types, and serde
  users compare values from different readers and writers without
  translating them.  It also keeps comparing recursive named types
  finite: a named type compares by name and encoding, never by walking
  its body.
- Where: `crates/superdb/src/types.rs` (`PartialEq for Type` and
  `NamedType`).

## Context caches the types it translates

- What: `Context::translate_type` caches each foreign type it
  translates, keyed by the foreign context and type ID.  Go's
  `TranslateType` encodes and decodes the type every time.
- Why: the BSUP writer translates the type of every value it writes
  into its own context, and values from a reader keep the reader's
  context.  The cache holds at most 4096 translations and is emptied
  when full, since the entries of a context that's gone are never used
  again (e.g., a value built in a fresh context per call).  The writer
  builds the values whose types it infers (`Writer::write_untyped`)
  in its own context, so it doesn't translate them at all.
- Where: `crates/superdb/src/context.rs` (`translate_type`,
  `MAX_TRANSLATED`).

## Recursive named types leak

- What: a recursive named type (e.g., `type list={next:list|null}`)
  holds an `Arc` cycle, so its context's types are never freed.
- Why: Go's garbage collector frees cycles; `Arc` doesn't, and weak
  references would cost every type access.  Contexts are few and
  long-lived, as in Go.  So code that runs per value mustn't translate
  types into a fresh context: SUP formatting checks a container's
  values against its type instead of creating their types.  Formatting a value of a super type still defuses it
  in a fresh context (`sup::format_value`, `Value`'s `Display`), which
  leaks if its types include a recursive named type.
- Where: `crates/superdb/src/types.rs` (`NamedType`),
  `crates/superdb/src/sup.rs`.

## Type decoding is depth-bounded

- What: decoding a type value or a typedefs table fails past
  `MAX_TYPE_DEPTH` (2000) levels of nesting.  Go recurses without a
  bound.
- Why: a malformed or hostile input shouldn't overflow the stack.
- Where: `crates/superdb/src/context.rs` (`decode_type_value`),
  `crates/superdb/src/typedefs.rs` (`TypeDefsMapper`, `MAX_TYPE_DEPTH`).

## Rebinding a typedef name returns an error

- What: `TypeDefsBuilder` returns `Error::Redefined` when a typedef
  binds a name that's already bound to a different type, where Go's
  `TypeDefsBuilder` panics.  `Context::lookup_type_named` returns the
  same error, as Go's does.
- Why: a library shouldn't panic on input.
- Where: `crates/superdb/src/typedefs.rs` (`check_binding`).

## TypeDefsMapper drops its patches and snapshots copy

- What: Rust's `TypeDefsMapper` removes the patches of a block of
  mutually recursive named types once they're bound; Go keeps them.
  `TypeDefsBuilder::snapshot` copies the table, where Go's
  `TypeDefsSnapshot` shares its storage.
- Why: Rust can't share the builder's growing buffer without unsafe
  code, and stale patches are never read again.
- Where: `crates/superdb/src/typedefs.rs`.

## TypeRef and TypeDefsMerger aren't ported

- What: `superdb` has no ref types (`TypeRef`, typedef code 11, type
  value code 59) and no `TypeDefsMerger`.  A ref typedef or type value
  is a decoding error.
- Why: nothing ported uses them yet.
- Where: `crates/superdb/src/typedefs.rs`, `crates/superdb/src/context.rs`.

## DecodeTypeValue panics on option(none) (Go bug)

- What: Go's `Context.DecodeTypeValue` calls `LookupTypeOption`, which
  panics when the inner type is `none`, `missing` or an option, so the
  type value `0x3a1f` (`option(none)`) panics Go.  Rust returns an
  error.
  - Repro: `c.DecodeTypeValue([]byte{super.TypeValueOption,
    byte(super.IDNone)})` panics with `&{}`.
- Why: input shouldn't panic the decoder.
- Where: `crates/superdb/src/context.rs` (`decode_type_value`,
  `try_lookup_type_option`); test `option_of_none_type_value_is_an_error`.
  Go's `context.go`.  Not yet fixed in Go.

## An empty IP body is malformed (Go bug)

- What: Go decodes an `ip` value with an empty body as its zero
  `netip.Addr` (`netip.Addr.UnmarshalBinary` accepts it), and Go's SUP
  formatter prints that as `invalid IP`, which Go's own SUP reader
  rejects.  Rust rejects the empty body when it decodes the value
  ("malformed BSUP: bad ip body"), as it does any body that isn't 4 or 16
  bytes, so `Value::Ip` holds an `IpAddr`.
  - Repro: `super.Marshal(super.NewContext(), struct{ A netip.Addr }{})`
    formats as `{A:invalid IP}`, and `echo '{A:invalid IP}' | super -i
    sup -s -` fails with `syntax error at "invalid"`.
  - Rust ports a Go `netip.Addr` that may be zero as an
    `Option<IpAddr>` (`None` marshals as `null`).
- Why: a value Rust accepts must print as SUP that reads back.
- Where: `crates/superdb/src/value.rs` (`decode_ip`), test
  `empty_ip_is_an_error`.  superdb-vector's `scode::decode_ip` still
  decodes the zero `Addr` for Go's vector code, but its values become
  `Value`s through `Value::decode`.  Not yet fixed in Go.

## tags_from_rle fails on a run past its tags (Go bug)

- What: Go's `TagsFromRLE` indexes past its slice of tags, and panics,
  when a run of tag 1 extends past the `n` tags.  Rust's
  `superdb_vector::tags_from_rle` returns an error, and
  `Union::from_rle`, `Union::none_rle` and `OptionVec::from_rle` check
  the runs and fail the same way.  (Go's `NewUnionFromRLE` defers the
  panic until the tags are decoded.)  As in Go, a run of tag 0 past the
  tags, or an empty run of tag 1 after them, is not an error.
  - Repro: `vector.TagsFromRLE([]uint32{4}, 3)` panics with an index
    out of range.
- Why: malformed input shouldn't panic.
- Where: `crates/superdb-vector/src/union.rs` (`tags_from_rle`,
  `none_runs`), `crates/superdb-vector/src/option.rs`; test
  `tags_from_rle_malformed_runs`.  Go's `vector/union.go`.  Not yet
  fixed in Go.

## Marshal: the static types of leaf types

- What: the static type Rust gives a leaf type (`Marshal::lookup_type`,
  used for an empty slice's element type) is the type of its values.
  Go's `Marshaler.lookupType` special-cases none of these types (only
  `encodeAny` does), so it differs:
  - `netip.Addr`: Go's is the record of its unexported fields,
    `{addr:{hi:uint64,lo:uint64},z:{value:{isV6:bool,zoneV6:string}}}`;
    Rust's (`IpAddr`) is `ip`.
  - `nano.Ts`: Go's is `int64`; Rust's (`Timestamp`) is `timestamp`.
  - `super.Value`: Go's is `{typ:null,base:uint8,len:uint64}`; Rust's
    is `super(all)`.
  - `super.Type` (Go bug, fixed in Rust): Go's is `null`, though
    `lookupType` means to give it `super(all)`: it compares the
    interface's package path with `"super"`, where the path is
    `github.com/superdb/super`, so the check never matches.  Rust gives
    it `type`, the type of the type values it marshals as.
    - Repro: `super.Marshal(super.NewContext(), []super.Type{})` has
      type `[null]` in Go; `marshal(&Context::new(), &Vec::<Type>::new())`
      has type `[type]` in Rust (test `empty_slices_have_static_types`).
    - Effect on comparisons with Go: none in the DAG corpus (no Go DAG
      struct has a `super.Type` field; 1329 queries round-trip
      identically in each of the three modes).
  Go's static type of a struct also includes its unexported fields and
  those tagged `json:"-"`, which it doesn't encode; a Rust type's
  `lookup_type` lists the fields it encodes.
- Why: these are the types the values marshal as, and nothing ported
  depends on Go's (superdb-dag marshals none of these types).
- Where: `crates/superdb/src/marshal.rs`; Go's `marshal.go`.  The
  package-path bug isn't fixed in Go yet.

## Waiting for a named type to be bound (Go bugs)

- What: when `Context::decode_type_value` (and so `translate_type`)
  finds a name that another thread has declared but not yet bound, Rust
  waits for the binding and then checks it.  Go compares the inner type
  with the still-unbound named type's, so concurrent decodes of a valid
  type value fail spuriously ("bad type value encoding").
  - Repro: 4 threads decoding the type value of `foo` (a record of 200
    fields) into a shared fresh context, 2000 times: Go fails some
    decodes; Rust fails none.
- What: a thread doesn't wait for a name it declared and hasn't bound
  (e.g., the type value `foo={x:foo=int64}`, which defines `foo` inside
  its own definition, or a name declared with `declare_type_named` and
  not bound): that's an error.  Go returns an error for the type value.
- What: a thread doesn't wait for a name whose declaring thread waits,
  directly or through other threads, for a name the waiting thread
  declared; that's an error.  This happens when two threads map the same
  mutually recursive types from different roots into one context, e.g.,
  `A={b:B|null}` and `B={a:A|null}` from typedefs tables that list `A`
  first and `B` first, since `declareBlock` declares only the names a
  root's loop revisits, so each thread declares its root and then waits
  for the other's.  Go deadlocks there (reproduced with two
  TypeDefsMappers).  Rust fails both lookups instead (about 1 time in
  25), and the names stay bound to `missing` in that context.  A fix
  would declare a loop's whole strongly connected component at once,
  which changes the order of the type IDs from Go's.
- Where: `crates/superdb/src/types.rs` (`NamedType::wait`),
  `crates/superdb/src/context.rs` (`decode`, `declare_block`); Go's
  `context.go`.  Not yet fixed in Go.

## Marshal of Vec<u8>

- What: Go marshals a `[]byte` as `bytes`.  Rust's `Marshal for Vec<T>`
  can't single out `Vec<u8>` (no specialization), so a `Vec<u8>` is an
  array of `uint8`; a type that ports a `[]byte` implements `Marshal`
  itself (e.g., `superdb_dag::TypeDefs`).
- Where: `crates/superdb/src/marshal.rs`.

## SUP formatting of values of named types

- What: `superdb::sup` now leaves out the decorations implied by a
  named type (`{next:null}::list`, not `{next:null::(list|null)}::list`)
  and omits absent optional fields in them, as Go does.  It still
  differs from Go in places, e.g., Go writes an array of a named union
  as `[1.5,{w:2.,h:3.}]::[Shape]` where Rust writes
  `[1.5::Shape_Circle,{w:2.,h:3.}::Shape_Rect]`.  Both parse to the same
  value.  A zero IP (an empty body) formats as `invalid IP`, as Go's
  does.
- Where: `crates/superdb/src/sup.rs`.
