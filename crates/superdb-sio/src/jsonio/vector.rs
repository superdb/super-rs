//! Building a batch of JSON values straight into vectors (the role of Go's
//! `sio/jsonio/jsonvec`).
//!
//! Go's `jsonvec` fuses a batch into vectors of super types with per-value
//! subtypes, which queries and writers defuse.  The Rust runtime takes each
//! value with its own type, as [`super::Reader`] types it (see
//! [`super::builder`]), so [`VectorBuilder`] builds what a
//! `DynamicValueBuilder` builds from those values: a vector of each type,
//! in order of first appearance, under a `Dynamic` if there's more than
//! one.  It does that without the values.
//!
//! The parser's callbacks write each value into a flat tape of nodes and
//! work out its type bottom-up as a *shape*: a small integer interned in
//! [`Shapes`], which lives as long as the builder.  Keys and record shapes
//! are predicted from the ones seen before them, so values of a few types
//! cost a comparison per key and per object, no hashing, and no locking.
//! Each shape's [`Type`] is looked up in the context once.  The value's
//! tape is then written into the builder of its shape, a tree of the
//! vectors' columns.  An ASCII string without escapes is copied once, from
//! the input into its column.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use superdb::{Context, Field, Type};
use superdb_vector::bitvec::Bits;
use superdb_vector::{
    Any, Array, Bool, BytesTable, Dynamic, Float, Int, Map, NoneVec, Null, Record, Rle, StringVec,
    Union,
};

use super::builder::to_string;
use super::mappaths::{MapPaths, PathNode, Stats};
use super::reader::preorder_err;
use super::stream::{Batch, BytesTable as BytesTable2};
use super::{Error, go_quote};
use crate::sonic::visitor::{Visitor, preorder};

/// The FxHash function (rustc's), which is much faster than SipHash on
/// the small integer keys here (names and shapes as numbers).  Keys made
/// of the input's bytes are hashed with the standard library's SipHash,
/// whose random keys resist inputs crafted to collide.
#[derive(Default, Clone, Copy)]
struct Fx(u64);

impl Fx {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for Fx {
    #[inline]
    fn write(&mut self, mut b: &[u8]) {
        while b.len() >= 8 {
            self.add(u64::from_le_bytes(b[..8].try_into().unwrap()));
            b = &b[8..];
        }
        if b.len() >= 4 {
            self.add(u64::from(u32::from_le_bytes(b[..4].try_into().unwrap())));
            b = &b[4..];
        }
        for &c in b {
            self.add(u64::from(c));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    /// The low bits of the state depend only on the low bits of what was
    /// added last, and the table picks buckets by the low bits, so the
    /// state is mixed (as rustc-hash 2 does).
    #[inline]
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;
type FxSet<K> = HashSet<K, BuildHasherDefault<Fx>>;

/// The shapes of the primitive values.
const NULL: u32 = 0;
const BOOL: u32 = 1;
const INT64: u32 = 2;
const FLOAT64: u32 = 3;
const STRING: u32 = 4;
/// The element shape of an empty array or map.
const NONE: u32 = 5;

/// No name or shape, in predictions.
const NO_NAME: u32 = u32::MAX;
const NO_SHAPE: u32 = u32::MAX;

/// The kinds of the keys of interned shapes.
const KEY_RECORD: u32 = 0;
const KEY_ARRAY: u32 = 1;
const KEY_MAP: u32 = 2;
const KEY_UNION: u32 = 3;

/// A type as the builder knows it, with its parts as shapes.
enum Shape {
    Primitive,
    /// The fields' names (see [`Shapes::names`]) and shapes, in order.
    Record(Box<[(u32, u32)]>),
    Array(u32),
    /// A map with string keys and values of this shape.
    Map(u32),
    /// The members in the order of the union type's members.
    Union(Box<[u32]>),
}

/// The shapes a builder has seen and their types in its context.
pub struct Shapes {
    sctx: Context,
    /// A key's bytes as read, and as converted by `to_string`, to its name
    /// number.  Keys are compared as converted (see [`to_string`]).
    raw_names: HashMap<Box<[u8]>, u32>,
    conv_names: HashMap<Box<str>, u32>,
    names: Vec<Box<str>>,
    /// Predictions, which save hashing keys and shapes when values are
    /// alike: each name's bytes as first read, the name that last followed
    /// each name in an object (`succ`), the last first key of an object in
    /// a field of each name (`first`) or elsewhere (`first_top`), and the
    /// last record shape whose first field had each name (`rec`).
    raw: Vec<Box<[u8]>>,
    succ: Vec<u32>,
    first: Vec<u32>,
    first_top: u32,
    rec: Vec<u32>,
    shapes: Vec<Shape>,
    types: Vec<Type>,
    /// The shapes by their keys: a kind and its parts (see `KEY_*`).
    ids: FxMap<Box<[u32]>, u32>,
    key: Vec<u32>,
}

impl Shapes {
    fn new(sctx: &Context) -> Shapes {
        let mut s = Shapes {
            sctx: sctx.clone(),
            raw_names: HashMap::new(),
            conv_names: HashMap::new(),
            names: Vec::new(),
            raw: Vec::new(),
            succ: Vec::new(),
            first: Vec::new(),
            first_top: NO_NAME,
            rec: Vec::new(),
            shapes: Vec::new(),
            types: Vec::new(),
            ids: FxMap::default(),
            key: Vec::new(),
        };
        for t in [
            Type::NULL,
            Type::BOOL,
            Type::INT64,
            Type::FLOAT64,
            Type::STRING,
            Type::NONE,
        ] {
            s.shapes.push(Shape::Primitive);
            s.types.push(t);
        }
        s
    }

    /// The number of the name of key `raw`.
    #[inline]
    fn name(&mut self, raw: &[u8]) -> u32 {
        if let Some(&n) = self.raw_names.get(raw) {
            return n;
        }
        let conv = to_string(raw);
        let n = match self.conv_names.get(conv.as_str()) {
            Some(&n) => n,
            None => {
                let n = self.names.len() as u32;
                self.names.push(conv.clone().into_boxed_str());
                self.conv_names.insert(conv.into_boxed_str(), n);
                self.raw.push(raw.into());
                self.succ.push(NO_NAME);
                self.first.push(NO_NAME);
                self.rec.push(NO_SHAPE);
                n
            }
        };
        self.raw_names.insert(raw.into(), n);
        n
    }

    /// The number of the name of key `raw`, which follows the key named
    /// `prev` (or is first) in an object in a field named `ctx` (or
    /// elsewhere).
    #[inline]
    fn next_name(&mut self, raw: &[u8], prev: u32, ctx: u32) -> u32 {
        let guess = if prev != NO_NAME {
            self.succ[prev as usize]
        } else if ctx != NO_NAME {
            self.first[ctx as usize]
        } else {
            self.first_top
        };
        if guess != NO_NAME && *self.raw[guess as usize] == *raw {
            return guess;
        }
        let n = self.name(raw);
        if prev != NO_NAME {
            self.succ[prev as usize] = n;
        } else if ctx != NO_NAME {
            self.first[ctx as usize] = n;
        } else {
            self.first_top = n;
        }
        n
    }

    /// The shape whose key is in `self.key`, interned with `make` if it's
    /// new.
    fn intern(&mut self, make: impl FnOnce(&mut Shapes) -> (Shape, Type)) -> u32 {
        if let Some(&id) = self.ids.get(self.key.as_slice()) {
            return id;
        }
        let key: Box<[u32]> = self.key.as_slice().into();
        let (shape, typ) = make(self);
        let id = self.shapes.len() as u32;
        self.shapes.push(shape);
        self.types.push(typ);
        self.ids.insert(key, id);
        id
    }

    /// The shape of a record with `fields`, pairs of name and shape.
    fn record(&mut self, fields: &[(u32, u32)]) -> u32 {
        let first = fields.first().map(|f| f.0 as usize);
        if let Some(first) = first {
            let guess = self.rec[first];
            if guess != NO_SHAPE
                && let Shape::Record(f) = &self.shapes[guess as usize]
                && **f == *fields
            {
                return guess;
            }
        }
        let s = self.record_hashed(fields);
        if let Some(first) = first {
            self.rec[first] = s;
        }
        s
    }

    fn record_hashed(&mut self, fields: &[(u32, u32)]) -> u32 {
        self.key.clear();
        self.key.push(KEY_RECORD);
        for &(n, s) in fields {
            self.key.push(n);
            self.key.push(s);
        }
        self.intern(|s| {
            let tf = fields
                .iter()
                .map(|&(n, t)| Field::new(&*s.names[n as usize], s.types[t as usize].clone()))
                .collect();
            (
                Shape::Record(fields.into()),
                s.sctx.must_lookup_type_record(tf),
            )
        })
    }

    fn array(&mut self, elem: u32) -> u32 {
        self.key.clear();
        self.key.extend([KEY_ARRAY, elem]);
        self.intern(|s| {
            let t = s.sctx.lookup_type_array(&s.types[elem as usize]);
            (Shape::Array(elem), t)
        })
    }

    fn map(&mut self, val: u32) -> u32 {
        self.key.clear();
        self.key.extend([KEY_MAP, val]);
        self.intern(|s| {
            let t = s
                .sctx
                .lookup_type_map(&Type::STRING, &s.types[val as usize]);
            (Shape::Map(val), t)
        })
    }

    /// The shape of the elements of an array (or the values of a map) of
    /// the shapes in `elems`, which it sorts: none for no elements, the
    /// shape of all of them, or their union.
    fn elements(&mut self, elems: &mut [u32]) -> u32 {
        match elems {
            [] => return NONE,
            [s] => return *s,
            _ => {}
        }
        elems.sort_unstable();
        let mut n = 1;
        for i in 1..elems.len() {
            if elems[i] != elems[n - 1] {
                elems[n] = elems[i];
                n += 1;
            }
        }
        let members = &elems[..n];
        if let [s] = members {
            return *s;
        }
        self.key.clear();
        self.key.push(KEY_UNION);
        self.key.extend_from_slice(members);
        self.intern(|s| {
            let typ = s
                .sctx
                .unique_union(members.iter().map(|&m| s.types[m as usize].clone()))
                .expect("union of element types");
            let Type::Union(types) = &typ else {
                unreachable!("union of distinct types is {typ}")
            };
            // The members in the order of the type's (see compare_types).
            let ordered = types
                .iter()
                .map(|t| {
                    *members
                        .iter()
                        .find(|&&m| s.types[m as usize] == *t)
                        .expect("union member")
                })
                .collect();
            (Shape::Union(ordered), typ)
        })
    }
}

/// A node of a value's tape, in preorder.
#[derive(Clone, Copy)]
enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// A string's bytes: in the value's input, or, if the offset has
    /// [`ARENA`] set, in the tape's arena.
    Str(u32, u32),
    /// A record, followed by its fields' values.
    Record(u32),
    /// An array of `n` elements, followed by them.
    Array(u32, u32),
    /// A map, followed by its values: `entries[start..start+n]` are its
    /// entries, in order once it ends.
    Map(u32, u32, u32),
}

impl Node {
    #[inline]
    fn shape(&self) -> u32 {
        match *self {
            Node::Null => NULL,
            Node::Bool(_) => BOOL,
            Node::Int(_) => INT64,
            Node::Float(_) => FLOAT64,
            Node::Str(..) => STRING,
            Node::Record(s) | Node::Array(s, _) | Node::Map(s, _, _) => s,
        }
    }
}

/// The bit of a string's offset that puts it in the arena.
const ARENA: u32 = 1 << 31;

/// What a value's nodes refer to.
#[derive(Clone, Copy)]
struct Tape<'a> {
    nodes: &'a [Node],
    entries: &'a [Entry],
    /// The value's input.
    src: &'a [u8],
    arena: &'a [u8],
}

impl Tape<'_> {
    #[inline]
    fn str(&self, off: u32, len: u32) -> &[u8] {
        if off & ARENA != 0 {
            let off = (off & !ARENA) as usize;
            &self.arena[off..off + len as usize]
        } else {
            &self.src[off as usize..off as usize + len as usize]
        }
    }
}

/// A map entry: its key's bytes in the arena, as converted, and its value's
/// node.
#[derive(Clone, Copy)]
struct Entry {
    key: (u32, u32),
    node: u32,
}

/// An object or array being parsed.
struct Open<'m> {
    kind: OpenKind,
    /// Its node.
    node: u32,
    /// Where its fields begin in `fields`, or its elements' (or values')
    /// shapes in `elems`.
    start: u32,
    /// Where a map's entries begin in `pending`.
    estart: u32,
    /// Its number of elements or entries.
    n: u32,
    /// The names (or, for a map, keys) so far, once there are enough of
    /// them to be worth hashing.
    seen: Option<FxSet<u32>>,
    seen_keys: Option<HashSet<Box<[u8]>>>,
    /// The name of the last key of a record, and the name of the field the
    /// object (or the array it's in) is in, for predicting names.
    prev: u32,
    ctx: u32,
    /// For map detection: the current key as read, the map path node, and
    /// the statistics node.
    key: Vec<u8>,
    path: Option<&'m PathNode>,
    stats: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum OpenKind {
    Record,
    Map,
    Array,
}

/// The number of keys an object has before its duplicate check hashes
/// them (as in [`super::builder`]).
const SEEN_MIN: usize = 16;

/// The parser's callbacks: they build one value's tape and shape.
struct Parse<'a, 'm> {
    /// The value's input.
    src: &'a [u8],
    shapes: &'a mut Shapes,
    tape: &'a mut Vec<Node>,
    arena: &'a mut Vec<u8>,
    /// The fields (name, shape) of the open records.
    fields: &'a mut Vec<(u32, u32)>,
    /// The element shapes of the open arrays and maps, without repeats in
    /// a row.
    elems: &'a mut Vec<u32>,
    /// The entries of the open maps.
    pending: &'a mut Vec<Entry>,
    /// The entries of the maps that have ended, each map's in order.
    entries: &'a mut Vec<Entry>,
    stack: &'a mut Vec<Open<'m>>,
    /// The map paths' root, and the detection statistics if reading maps.
    maps: Option<&'m PathNode>,
    stats: Option<&'a mut Stats>,
    /// The value's shape, once it's complete.
    top: u32,
}

impl<'m> Parse<'_, 'm> {
    /// Records that a value of shape `s` is complete, in its container.
    #[inline]
    fn done(&mut self, s: u32) {
        let Some(open) = self.stack.last_mut() else {
            self.top = s;
            return;
        };
        match open.kind {
            OpenKind::Record => self.fields.last_mut().unwrap().1 = s,
            OpenKind::Array | OpenKind::Map => {
                open.n += 1;
                if self.elems.len() == open.start as usize || *self.elems.last().unwrap() != s {
                    self.elems.push(s);
                }
            }
        }
    }

    /// The map path node and statistics node of the value about to begin
    /// (as in [`super::builder`]).
    fn child(&mut self) -> (Option<&'m PathNode>, usize) {
        match self.stack.last() {
            None => (self.maps, 0),
            Some(open) => match open.kind {
                OpenKind::Array => {
                    let node = open.path.and_then(PathNode::elem);
                    let stats = match &mut self.stats {
                        Some(s) => s.elem(open.stats),
                        None => 0,
                    };
                    (node, stats)
                }
                kind => {
                    let node = open.path.and_then(|n| n.field(&open.key));
                    let stats = match &mut self.stats {
                        Some(s) if kind == OpenKind::Map => s.val(open.stats),
                        Some(s) => s.field(open.stats, &open.key),
                        None => 0,
                    };
                    (node, stats)
                }
            },
        }
    }

    fn open(&mut self, kind: OpenKind, node: u32, path: Option<&'m PathNode>, stats: usize) {
        let start = match kind {
            OpenKind::Record => self.fields.len(),
            _ => self.elems.len(),
        };
        let ctx = match self.stack.last() {
            Some(p) if p.kind == OpenKind::Record => self.fields.last().map_or(NO_NAME, |f| f.0),
            Some(p) if p.kind == OpenKind::Array => p.ctx,
            _ => NO_NAME,
        };
        self.stack.push(Open {
            prev: NO_NAME,
            ctx,
            kind,
            node,
            start: start as u32,
            estart: self.pending.len() as u32,
            n: 0,
            seen: None,
            seen_keys: None,
            key: Vec::new(),
            path,
            stats,
        });
    }

    /// The string `v`, in Unicode NFC if `nfc`: in the input if it's an
    /// ASCII string there (without escapes), else in the arena.
    fn push_str(&mut self, v: &[u8], nfc: bool) -> (u32, u32) {
        let ascii = v.is_ascii();
        let base = self.src.as_ptr() as usize;
        let at = v.as_ptr() as usize;
        if ascii && at >= base && at + v.len() <= base + self.src.len() {
            return ((at - base) as u32, v.len() as u32);
        }
        let off = self.arena.len();
        if ascii {
            self.arena.extend_from_slice(v);
        } else {
            let s = to_string(v);
            if nfc {
                self.arena.extend_from_slice(superdb::nfc(&s).as_bytes());
            } else {
                self.arena.extend_from_slice(s.as_bytes());
            }
        }
        (off as u32 | ARENA, (self.arena.len() - off) as u32)
    }
}

impl Visitor for Parse<'_, '_> {
    type Error = Error;

    fn on_null(&mut self) -> Result<(), Error> {
        self.tape.push(Node::Null);
        self.done(NULL);
        Ok(())
    }

    fn on_bool(&mut self, v: bool) -> Result<(), Error> {
        self.tape.push(Node::Bool(v));
        self.done(BOOL);
        Ok(())
    }

    fn on_string(&mut self, v: &[u8]) -> Result<(), Error> {
        // Go's jsonvec.String.OnString puts strings (but not keys) in NFC.
        let (off, len) = self.push_str(v, true);
        self.tape.push(Node::Str(off, len));
        self.done(STRING);
        Ok(())
    }

    fn on_int64(&mut self, v: i64) -> Result<(), Error> {
        self.tape.push(Node::Int(v));
        self.done(INT64);
        Ok(())
    }

    fn on_float64(&mut self, v: f64) -> Result<(), Error> {
        self.tape.push(Node::Float(v));
        self.done(FLOAT64);
        Ok(())
    }

    fn on_object_begin(&mut self) -> Result<(), Error> {
        let (path, stats) = if self.stats.is_some() || self.maps.is_some() {
            self.child()
        } else {
            (None, 0)
        };
        let is_map = path.is_some_and(PathNode::is_map);
        if !is_map && let Some(s) = &mut self.stats {
            s.nodes[stats].rows += 1;
        }
        let node = self.tape.len() as u32;
        if is_map {
            self.tape.push(Node::Map(0, 0, 0));
            self.open(OpenKind::Map, node, path, stats);
        } else {
            self.tape.push(Node::Record(0));
            self.open(OpenKind::Record, node, path, stats);
        }
        Ok(())
    }

    fn on_object_key(&mut self, raw: &[u8]) -> Result<(), Error> {
        let open = self.stack.last_mut().expect("key outside an object");
        let dup = if open.kind == OpenKind::Record {
            let name = self.shapes.next_name(raw, open.prev, open.ctx);
            open.prev = name;
            let start = open.start as usize;
            let dup = match &mut open.seen {
                Some(seen) => !seen.insert(name),
                None => {
                    let fields = &self.fields[start..];
                    let dup = fields.iter().any(|&(n, _)| n == name);
                    if !dup && fields.len() + 1 >= SEEN_MIN {
                        let mut set: FxSet<u32> = fields.iter().map(|&(n, _)| n).collect();
                        set.insert(name);
                        open.seen = Some(set);
                    }
                    dup
                }
            };
            if let Some(s) = &mut self.stats {
                // Go's Record.Field adds the key to the record's keys
                // before its duplicate check.
                s.field(open.stats, raw);
                if !dup {
                    s.nodes[open.stats].present += 1;
                }
            }
            if !dup {
                self.fields.push((name, NULL));
            }
            dup
        } else {
            let off = self.arena.len();
            let conv = to_string(raw);
            let conv = conv.as_bytes();
            let dup = match &mut open.seen_keys {
                Some(seen) => !seen.insert(conv.into()),
                None => {
                    let entries = &self.pending[open.estart as usize..];
                    let arena = &*self.arena;
                    let key = |e: &Entry| &arena[e.key.0 as usize..(e.key.0 + e.key.1) as usize];
                    let dup = entries.iter().any(|e| key(e) == conv);
                    if !dup && entries.len() + 1 >= SEEN_MIN {
                        let mut set: HashSet<Box<[u8]>> =
                            entries.iter().map(|e| key(e).into()).collect();
                        set.insert(conv.into());
                        open.seen_keys = Some(set);
                    }
                    dup
                }
            };
            if !dup {
                self.arena.extend_from_slice(conv);
                self.pending.push(Entry {
                    key: (off as u32, conv.len() as u32),
                    node: self.tape.len() as u32,
                });
            }
            dup
        };
        if dup {
            return Err(Error::new(format!("duplicate field {}", go_quote(raw))));
        }
        if self.stats.is_some() || self.maps.is_some() {
            open.key.clear();
            open.key.extend_from_slice(raw);
        }
        Ok(())
    }

    fn on_object_end(&mut self) -> Result<(), Error> {
        let open = self.stack.pop().expect("object end outside an object");
        let start = open.start as usize;
        let s = if open.kind == OpenKind::Record {
            let s = self.shapes.record(&self.fields[start..]);
            self.fields.truncate(start);
            self.tape[open.node as usize] = Node::Record(s);
            s
        } else {
            let val = self.shapes.elements(&mut self.elems[start..]);
            self.elems.truncate(start);
            let s = self.shapes.map(val);
            let pstart = open.estart as usize;
            let estart = self.entries.len();
            self.entries.extend_from_slice(&self.pending[pstart..]);
            self.pending.truncate(pstart);
            // Go's super.NormalizeMap sorts a map's entries by the bytes of
            // each key's encoding: its length as a uvarint, then its bytes.
            let arena = &*self.arena;
            let key = |e: &Entry| &arena[e.key.0 as usize..(e.key.0 + e.key.1) as usize];
            self.entries[estart..].sort_by(|a, b| {
                let (ka, kb) = (key(a), key(b));
                uvarint(ka.len())
                    .cmp(&uvarint(kb.len()))
                    .then_with(|| ka.cmp(kb))
            });
            let n = (self.entries.len() - estart) as u32;
            self.tape[open.node as usize] = Node::Map(s, estart as u32, n);
            s
        };
        self.done(s);
        Ok(())
    }

    fn on_array_begin(&mut self) -> Result<(), Error> {
        let (path, stats) = if self.stats.is_some() || self.maps.is_some() {
            self.child()
        } else {
            (None, 0)
        };
        let node = self.tape.len() as u32;
        self.tape.push(Node::Array(0, 0));
        self.open(OpenKind::Array, node, path, stats);
        Ok(())
    }

    fn on_array_end(&mut self) -> Result<(), Error> {
        let open = self.stack.pop().expect("array end outside an array");
        let start = open.start as usize;
        let elem = self.shapes.elements(&mut self.elems[start..]);
        self.elems.truncate(start);
        let s = self.shapes.array(elem);
        self.tape[open.node as usize] = Node::Array(s, open.n);
        self.done(s);
        Ok(())
    }
}

/// The bytes of `n` as a uvarint, as a sort key (a short array).
fn uvarint(mut n: usize) -> ([u8; 10], usize) {
    let mut b = [0u8; 10];
    let mut i = 0;
    while n >= 0x80 {
        b[i] = n as u8 | 0x80;
        n >>= 7;
        i += 1;
    }
    b[i] = n as u8;
    (b, i + 1)
}

/// Runs `f` with stack to spare: values nest up to 4096 deep.
#[inline]
fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(128 * 1024, 2 << 20, f)
}

/// A child builder, dropped with stack to spare (values nest thousands
/// deep).
struct Child(Option<Box<Column>>);

impl Child {
    fn new(c: Column) -> Child {
        Child(Some(Box::new(c)))
    }

    fn get(&mut self) -> &mut Column {
        self.0.as_mut().expect("child")
    }

    fn take(mut self) -> Column {
        *self.0.take().expect("child")
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            grow(|| drop(c));
        }
    }
}

/// The builder of the vector of one shape (what `new_value_builder` makes
/// for its type).
enum Column {
    Null(u32),
    Bool(Bits),
    Int(Vec<i64>),
    Float(Vec<f64>),
    String(BytesTable),
    None(u32),
    Record {
        shape: u32,
        fields: Vec<Column>,
        len: u32,
    },
    Array {
        shape: u32,
        offsets: Vec<u32>,
        elems: Child,
    },
    Map {
        shape: u32,
        offsets: Vec<u32>,
        keys: BytesTable,
        vals: Child,
    },
    Union {
        shape: u32,
        members: Vec<Column>,
        /// The members' shapes.
        shapes: Box<[u32]>,
        /// As in a `UnionValueBuilder`: runs of the first member if the
        /// union has two, else tags.
        rle: Option<Rle>,
        count: u32,
        tags: Vec<u32>,
    },
}

impl Column {
    fn new(shapes: &Shapes, s: u32) -> Column {
        grow(|| match &shapes.shapes[s as usize] {
            Shape::Primitive => match s {
                NULL => Column::Null(0),
                BOOL => Column::Bool(Bits::default()),
                INT64 => Column::Int(Vec::new()),
                FLOAT64 => Column::Float(Vec::new()),
                STRING => Column::String(BytesTable::new_empty(0)),
                NONE => Column::None(0),
                _ => unreachable!("primitive shape {s}"),
            },
            Shape::Record(fields) => Column::Record {
                shape: s,
                fields: fields
                    .iter()
                    .map(|&(_, f)| Column::new(shapes, f))
                    .collect(),
                len: 0,
            },
            Shape::Array(e) => Column::Array {
                shape: s,
                offsets: vec![0],
                elems: Child::new(Column::new(shapes, *e)),
            },
            Shape::Map(v) => Column::Map {
                shape: s,
                offsets: vec![0],
                keys: BytesTable::new_empty(0),
                vals: Child::new(Column::new(shapes, *v)),
            },
            Shape::Union(members) => Column::Union {
                shape: s,
                members: members.iter().map(|&m| Column::new(shapes, m)).collect(),
                shapes: members.clone(),
                rle: (members.len() == 2).then(Rle::new),
                count: 0,
                tags: Vec::new(),
            },
        })
    }

    /// Writes the value at `tape[i]` and returns the index of the node
    /// after it.
    fn write(&mut self, t: &Tape, i: usize, depth: usize) -> usize {
        if matches!(
            self,
            Column::Record { .. }
                | Column::Array { .. }
                | Column::Map { .. }
                | Column::Union { .. }
        ) {
            // Check for room on the stack only now and then.
            if depth % 128 == 127 {
                return grow(|| self.write_nested(t, i, depth));
            }
            return self.write_nested(t, i, depth);
        }
        match (self, t.nodes[i]) {
            (Column::Null(n), Node::Null) => *n += 1,
            (Column::Bool(b), Node::Bool(v)) => b.append(v),
            (Column::Int(vals), Node::Int(v)) => vals.push(v),
            (Column::Float(vals), Node::Float(v)) => vals.push(v),
            (Column::String(table), Node::Str(off, len)) => table.append(t.str(off, len)),
            (_, node) => unreachable!("node of shape {} in another's column", node.shape()),
        }
        i + 1
    }

    fn write_nested(&mut self, t: &Tape, i: usize, depth: usize) -> usize {
        let depth = depth + 1;
        match (self, t.nodes[i]) {
            (Column::Record { fields, len, .. }, Node::Record(_)) => {
                *len += 1;
                let mut i = i + 1;
                for f in fields {
                    i = f.write(t, i, depth);
                }
                i
            }
            (Column::Array { offsets, elems, .. }, Node::Array(_, n)) => {
                let elems = elems.get();
                let mut i = i + 1;
                for _ in 0..n {
                    i = elems.write(t, i, depth);
                }
                let off = *offsets.last().unwrap() + n;
                offsets.push(off);
                i
            }
            (
                Column::Map {
                    offsets,
                    keys,
                    vals,
                    ..
                },
                Node::Map(_, start, n),
            ) => {
                let vals = vals.get();
                let mut end = i + 1;
                for e in &t.entries[start as usize..(start + n) as usize] {
                    keys.append(&t.arena[e.key.0 as usize..(e.key.0 + e.key.1) as usize]);
                    end = end.max(vals.write(t, e.node as usize, depth));
                }
                let off = *offsets.last().unwrap() + n;
                offsets.push(off);
                end
            }
            (
                Column::Union {
                    members,
                    shapes,
                    rle,
                    count,
                    tags,
                    ..
                },
                node,
            ) => {
                let s = node.shape();
                let tag = shapes
                    .iter()
                    .position(|&m| m == s)
                    .expect("union member shape");
                let next = members[tag].write(t, i, depth);
                match rle {
                    Some(rle) => {
                        if tag == 0 {
                            rle.touch(*count);
                        }
                        *count += 1;
                    }
                    None => tags.push(tag as u32),
                }
                next
            }
            (_, node) => unreachable!("node of shape {} in another's column", node.shape()),
        }
    }

    fn build(self, shapes: &Shapes) -> Any {
        grow(|| {
            let typ = |s: u32| shapes.types[s as usize].clone();
            match self {
                Column::Null(n) => Null::new(n).into(),
                Column::Bool(bits) => Bool::new(bits).into(),
                Column::Int(vals) => Int::new(Type::INT64, vals).into(),
                Column::Float(vals) => Float::new(Type::FLOAT64, vals).into(),
                Column::String(t) => StringVec::new(t).into(),
                Column::None(n) => NoneVec::new(n).into(),
                Column::Record { shape, fields, len } => {
                    let fields = fields.into_iter().map(|f| f.build(shapes)).collect();
                    Record::new(typ(shape), fields, len).into()
                }
                Column::Array {
                    shape,
                    offsets,
                    elems,
                } => Array::new(typ(shape), offsets, elems.take().build(shapes)).into(),
                Column::Map {
                    shape,
                    offsets,
                    keys,
                    vals,
                } => Map::new(
                    typ(shape),
                    offsets,
                    StringVec::new(keys).into(),
                    vals.take().build(shapes),
                )
                .into(),
                Column::Union {
                    shape,
                    members,
                    rle,
                    count,
                    tags,
                    ..
                } => {
                    let vecs = members.into_iter().map(|m| m.build(shapes)).collect();
                    match rle {
                        Some(rle) => Union::from_rle(typ(shape), rle.end(count), vecs)
                            .expect("union runs")
                            .into(),
                        None => Union::new(typ(shape), tags, vecs).into(),
                    }
                }
            }
        })
    }
}

/// Builds batches of JSON values into vectors.  A builder keeps the
/// shapes it has seen from batch to batch, so each parallel reader has its
/// Builds batches of JSON values into vectors.  A builder keeps the
/// shapes it has seen from batch to batch, so each parallel reader has its
/// own.
pub struct VectorBuilder {
    shapes: Shapes,
    tape: Vec<Node>,
    arena: Vec<u8>,
    fields: Vec<(u32, u32)>,
    elems: Vec<u32>,
    pending: Vec<Entry>,
    entries: Vec<Entry>,
}

/// The columns of a batch being built: a column for each top-level shape,
/// in order of first appearance, and each value's column (a
/// `DynamicValueBuilder`).
struct Columns {
    tags: Vec<u32>,
    columns: Vec<Column>,
    which: FxMap<u32, u32>,
    /// The last value's shape and column.
    last: Option<(u32, u32)>,
}

impl Columns {
    fn new(n: usize) -> Columns {
        Columns {
            tags: Vec::with_capacity(n),
            columns: Vec::new(),
            which: FxMap::default(),
            last: None,
        }
    }

    /// The column of shape `s`.
    #[inline]
    fn column(&mut self, shapes: &Shapes, s: u32) -> &mut Column {
        let col = match self.last {
            Some((last, col)) if last == s => col,
            _ => {
                let col = *self.which.entry(s).or_insert_with(|| {
                    self.columns.push(Column::new(shapes, s));
                    (self.columns.len() - 1) as u32
                });
                self.last = Some((s, col));
                col
            }
        };
        self.tags.push(col);
        &mut self.columns[col as usize]
    }
}

impl VectorBuilder {
    /// A builder whose vectors' types are in `sctx`.
    pub fn new(sctx: &Context) -> VectorBuilder {
        VectorBuilder {
            shapes: Shapes::new(sctx),
            tape: Vec::new(),
            arena: Vec::new(),
            fields: Vec::new(),
            elems: Vec::new(),
            pending: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Builds the values of `batch` and returns their vector (`None` if
    /// there are none) and the error, if any, after them: an error in a
    /// value, which ends the values, or else the batch's own.  The objects
    /// at the paths of `maps` are built as maps; if more objects look like
    /// maps (see [`MapPaths`]), their paths are added to `maps` and the
    /// batch is built again (as [`super::Reader`] does).
    pub fn build(
        &mut self,
        batch: &Batch,
        mut maps: Option<&mut MapPaths>,
    ) -> (Option<Any>, Option<Error>) {
        let table = &batch.table;
        let mut n = table.len();
        let mut err = None;
        loop {
            let mut stats = maps.as_ref().map(|_| Stats::new());
            let mut cols = Columns::new(n);
            let failed = {
                let root = maps.as_deref().and_then(|m| m.root.as_ref());
                self.values(table, n, root, stats.as_mut(), &mut cols)
            };
            if let Some((i, e)) = failed {
                err = Some(preorder_err(i, batch.start, table, e));
                n = i;
                if maps.is_some() {
                    // Map detection ignores the bad value and those after
                    // it, so build the values before it again.
                    continue;
                }
            }
            if let (Some(m), Some(stats)) = (maps.as_deref_mut(), &stats) {
                let mut more = m.clone();
                if more.detect(stats) {
                    // More objects look like maps: build the batch again
                    // with them as maps.
                    *m = more;
                    continue;
                }
            }
            let err = err.or_else(|| batch.err.as_ref().map(|e| Error::new(e.to_string())));
            return (self.finish(cols), err);
        }
    }

    /// Parses the first `n` values of `table` and writes each in its
    /// column.  Returns the index and error of a value that fails.
    fn values(
        &mut self,
        table: &BytesTable2,
        n: usize,
        maps: Option<&PathNode>,
        stats: Option<&mut Stats>,
        cols: &mut Columns,
    ) -> Option<(usize, Error)> {
        let mut stack = Vec::new();
        let mut p = Parse {
            src: &[],
            shapes: &mut self.shapes,
            tape: &mut self.tape,
            arena: &mut self.arena,
            fields: &mut self.fields,
            elems: &mut self.elems,
            pending: &mut self.pending,
            entries: &mut self.entries,
            stack: &mut stack,
            maps,
            stats,
            top: NULL,
        };
        for i in 0..n {
            p.tape.clear();
            p.arena.clear();
            p.fields.clear();
            p.elems.clear();
            p.pending.clear();
            p.entries.clear();
            p.stack.clear();
            let src = table.get(i);
            p.src = src;
            if let Err(e) = preorder(src, &mut p) {
                return Some((i, e));
            }
            let t = Tape {
                nodes: p.tape,
                entries: p.entries,
                src,
                arena: p.arena,
            };
            cols.column(p.shapes, p.top).write(&t, 0, 0);
        }
        None
    }

    fn finish(&self, cols: Columns) -> Option<Any> {
        let mut vecs: Vec<Any> = cols
            .columns
            .into_iter()
            .map(|c| c.build(&self.shapes))
            .collect();
        match vecs.len() {
            0 => None,
            1 => vecs.pop(),
            _ => Some(Dynamic::new(cols.tags, vecs).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsonio::{Reader, ReaderOpts, Stream};
    use superdb_vector::DynamicValueBuilder;

    /// A small xorshift generator, so the cases are reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn chance(&mut self, pct: usize) -> bool {
            self.below(100) < pct
        }

        fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
            &xs[self.below(xs.len())]
        }
    }

    /// Numbers that are ints, floats, or neither in interesting ways.
    const NUMBERS: &[&str] = &[
        "0",
        "-0",
        "1",
        "-1",
        "42",
        "9223372036854775807",
        "-9223372036854775808",
        "9223372036854775808",
        "-9223372036854775809",
        "18446744073709551616",
        "1.0",
        "-0.0",
        "0.5",
        "1e3",
        "1E-3",
        "-2.5e+10",
        "1e308",
        "4.9e-324",
        "123456789012345678901234567890",
        "0.1000000000000000055511151231257827",
    ];

    /// String contents (between the quotes), including escapes, surrogates,
    /// invalid UTF-8, and text that NFC changes.
    const STRINGS: &[&[u8]] = &[
        b"",
        b"a",
        b"key1",
        b"hello world",
        b"\\\"\\\\\\/\\b\\f\\n\\r\\t",
        b"\\u0041\\u00e9",
        b"\\ud83d\\ude00",
        b"\\ud83d",
        b"\\ude00x",
        b"\\u0000",
        b"e\\u0301",
        b"e\xcc\x81",
        b"\xc3\xa9",
        b"\xff",
        b"a\xfe\xff",
        b"\xf0\x9f",
        b"\xef\xbf\xbd",
        b"\xe2\x84\xab",
        b"\x01\x1f",
    ];

    /// Keys, some of which collide once converted (see `to_string`).
    const KEYS: &[&[u8]] = &[
        b"a",
        b"b",
        b"c",
        b"k",
        b"s",
        b"v",
        b"",
        b"\xff",
        b"\xfe",
        b"\xef\xbf\xbd",
        b"A\\u0301",
        b"\\u0061",
        b"long_key_name_x",
    ];

    struct Gen {
        rng: Rng,
        out: Vec<u8>,
    }

    impl Gen {
        fn ws(&mut self) {
            if self.rng.chance(10) {
                let w = *self.rng.pick(&[&b" "[..], b"\n", b"\t", b"\r\n", b"  \n "]);
                self.out.extend_from_slice(w);
            }
        }

        fn value(&mut self, depth: usize) {
            self.ws();
            let r = self.rng.below(100);
            match r {
                _ if depth > 5 => self.scalar(),
                0..=34 => self.scalar(),
                35..=59 => self.object(depth),
                60..=79 => self.array(depth),
                80..=82 => self.map_like(depth),
                83 if self.rng.chance(20) => self.deep(),
                _ => self.scalar(),
            }
            self.ws();
        }

        fn scalar(&mut self) {
            match self.rng.below(7) {
                0 => self.out.extend_from_slice(b"null"),
                1 => self.out.extend_from_slice(if self.rng.chance(50) {
                    b"true"
                } else {
                    b"false"
                }),
                2 | 3 => {
                    let n = *self.rng.pick(NUMBERS);
                    self.out.extend_from_slice(n.as_bytes())
                }
                4 => {
                    let n = self.rng.next() as i64 >> self.rng.below(64);
                    self.out.extend_from_slice(n.to_string().as_bytes())
                }
                _ => self.string(),
            }
        }

        fn string(&mut self) {
            self.out.push(b'"');
            let s = *self.rng.pick(STRINGS);
            self.out.extend_from_slice(s);
            self.out.push(b'"');
        }

        fn key(&mut self, k: &[u8]) {
            self.ws();
            self.out.push(b'"');
            self.out.extend_from_slice(k);
            self.out.extend_from_slice(b"\":");
        }

        fn object(&mut self, depth: usize) {
            self.out.push(b'{');
            let n = self.rng.below(5);
            let mut used = Vec::new();
            for i in 0..n {
                if i > 0 {
                    self.out.push(b',');
                }
                // Mostly distinct keys, sometimes a duplicate.
                let mut k = *self.rng.pick(KEYS);
                if used.contains(&k) && !self.rng.chance(3) {
                    k = b"zz";
                    if used.contains(&k) {
                        break;
                    }
                }
                used.push(k);
                self.key(k);
                self.value(depth + 1);
            }
            self.ws();
            self.out.push(b'}');
        }

        /// An object with many keys, which -json.maps may take for a map.
        fn map_like(&mut self, depth: usize) {
            self.out.push(b'{');
            let n = 60 + self.rng.below(10);
            let base = self.rng.below(1000);
            for i in 0..n {
                if i > 0 {
                    self.out.push(b',');
                }
                let k = format!("m{}", base + i * (1 + self.rng.below(3)));
                if self.rng.chance(1) {
                    self.key(b"\xff");
                } else {
                    self.key(k.as_bytes());
                }
                if self.rng.chance(80) {
                    self.scalar();
                } else {
                    self.value(depth + 1);
                }
            }
            self.out.push(b'}');
        }

        fn array(&mut self, depth: usize) {
            self.out.push(b'[');
            let n = self.rng.below(5);
            for i in 0..n {
                if i > 0 {
                    self.out.push(b',');
                }
                self.value(depth + 1);
            }
            self.ws();
            self.out.push(b']');
        }

        /// Deeply nested arrays or objects, sometimes deeper than the
        /// parser allows.
        fn deep(&mut self) {
            let n = *self.rng.pick(&[10, 100, 4095, 4097]);
            let obj = self.rng.chance(50);
            for _ in 0..n {
                self.out
                    .extend_from_slice(if obj { b"{\"a\":" } else { b"[" });
            }
            self.scalar();
            for _ in 0..n {
                self.out.push(if obj { b'}' } else { b']' });
            }
        }

        /// A document: values one after another, maybe with an error.
        fn document(&mut self) -> Vec<u8> {
            self.out.clear();
            let n = self.rng.below(40);
            for _ in 0..n {
                if self.rng.chance(2) {
                    // Garbage or a truncated value.
                    let junk = *self.rng.pick(&[
                        &b"x"[..],
                        b"{\"a\":",
                        b"[1,]",
                        b"{\"a\" 1}",
                        b"\"\\x\"",
                        b"tru",
                        b"1.",
                        b"-",
                        b"{\"a\":1}}",
                        b"]",
                    ]);
                    self.out.extend_from_slice(junk);
                    self.out.push(b'\n');
                    continue;
                }
                self.value(0);
                self.out.push(b'\n');
            }
            std::mem::take(&mut self.out)
        }
    }

    /// What reading `input` gives: each batch's vector (its structure and
    /// values), or an error.
    type Outcome = Vec<Result<(String, String), String>>;

    fn describe(vec: &Any) -> (String, String) {
        (
            superdb_vector::format(vec),
            superdb_vector::format_values(vec),
        )
    }

    /// The old path: values from [`Reader`], a batch at a time, built into
    /// vectors by a `DynamicValueBuilder`.
    fn by_values(sctx: &Context, input: &[u8], cap: usize, opts: &ReaderOpts) -> Outcome {
        let mut r = Reader::new(input, cap, opts.clone());
        let mut out = Vec::new();
        loop {
            match r.pull() {
                Ok(Some(vals)) => {
                    if vals.is_empty() {
                        continue;
                    }
                    let mut b = DynamicValueBuilder::new();
                    for v in &vals {
                        b.write_value(sctx, v);
                    }
                    out.push(Ok(describe(&b.build(sctx))));
                }
                Ok(None) => return out,
                Err(e) => {
                    out.push(Err(e.to_string()));
                    return out;
                }
            }
        }
    }

    /// The new path: batches from [`Stream`] built by a [`VectorBuilder`].
    fn by_vectors(sctx: &Context, input: &[u8], cap: usize, opts: &ReaderOpts) -> Outcome {
        let cap = if cap == 0 {
            super::super::DEFAULT_INPUT_CAP
        } else {
            cap
        };
        let byte_cap = if opts.input_cap_bytes == 0 {
            super::super::DEFAULT_BYTE_CAP
        } else {
            opts.input_cap_bytes
        };
        let s = Stream::new(input, cap, byte_cap);
        let mut b = VectorBuilder::new(sctx);
        let mut maps = opts.maps.then(MapPaths::default);
        let mut out = Vec::new();
        for batch in s {
            let (vec, err) = b.build(&batch, maps.as_mut());
            if let Some(vec) = vec {
                out.push(Ok(describe(&vec)));
            }
            if let Some(e) = err {
                out.push(Err(e.to_string()));
                return out;
            }
        }
        out
    }

    fn check(seed: u64, input: &[u8]) {
        let mut rng = Rng(seed | 1);
        for _ in 0..3 {
            let cap = *rng.pick(&[0, 1, 2, 3, 7, 1000]);
            let opts = ReaderOpts {
                input_cap_bytes: *rng.pick(&[0, 1, 50, 300]),
                maps: rng.chance(30),
            };
            let sctx = Context::new();
            let want = by_values(&sctx, input, cap, &opts);
            let got = by_vectors(&sctx, input, cap, &opts);
            if want != got {
                for (i, (w, g)) in want.iter().zip(got.iter()).enumerate() {
                    if w != g {
                        panic!(
                            "seed {seed} cap {cap} {opts:?}: batch {i} differs\ninput: {}\nwant {w:#?}\ngot {g:#?}",
                            String::from_utf8_lossy(input)
                        );
                    }
                }
                panic!(
                    "seed {seed} cap {cap} {opts:?}: {} batches, want {}\ninput: {}",
                    got.len(),
                    want.len(),
                    String::from_utf8_lossy(input)
                );
            }
        }
    }

    // The vector builder builds what a DynamicValueBuilder builds from the
    // values of the value reader, batch by batch, with the same errors.
    #[test]
    fn same_as_values() {
        let cases: u64 = superdb_testutil::scaled(400, 20000);
        for seed in 1..=cases {
            let mut g = Gen {
                rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                out: Vec::new(),
            };
            let input = g.document();
            check(seed, &input);
        }
    }

    // Hand-picked inputs.
    #[test]
    fn same_as_values_examples() {
        let inputs: &[&[u8]] = &[
            b"",
            b"\n\n",
            b"{}",
            b"[]",
            b"[[]]",
            b"[[],[1]]",
            b"[1,\"a\",1.5,null,true,{},[]]",
            b"[1,\"a\"]\n[\"a\",1]\n[1]\n",
            b"[[1],[\"a\"],[1,\"a\"]]",
            b"{\"a\":1}{\"a\":\"x\"}{\"a\":1}",
            b"{\"a\":1,\"b\":2}{\"b\":2,\"a\":1}",
            b"{\"a\":{\"b\":[{\"c\":1},{\"c\":\"x\"},{\"d\":null}]}}",
            b"{\"a\":1,\"a\":2}",
            b"1\n2\n{\"a\":1,\"a\":2}\n4\n",
            b"{\"\xff\":1,\"\xfe\":2}",
            b"{\"a\xff\":1,\"a\xef\xbf\xbd\":2}",
            b"\"e\\u0301\"\n{\"e\\u0301\":\"e\\u0301\"}",
            b"-0\n0\n-0.0\n1e400\n",
            b"9223372036854775807 9223372036854775808 -9223372036854775809",
            b"1\nx\n3\n",
            b"[1,\n\"\\x\"]",
            b"{\"a\":[1,2,3],\"b\":[\"x\"]}\n{\"a\":[],\"b\":[1.5,null]}",
        ];
        for (i, input) in inputs.iter().enumerate() {
            check(i as u64 + 1, input);
        }
    }

    // Maps, including maps of maps and arrays of maps.
    #[test]
    fn same_as_values_maps() {
        let obj = |p: &str, v: &str| {
            let mut s = String::from("{");
            for i in 0..70 {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&format!("\"{p}{i}\":{v}"));
            }
            s.push('}');
            s
        };
        let inner = obj("i", "1");
        let mut input = String::new();
        for k in 0..4 {
            input.push_str(&obj(&format!("k{k}_"), &inner));
            input.push('\n');
            input.push_str(&format!("[{},{}]\n", obj("x", "\"s\""), obj("y", "2.5")));
            input.push_str(&format!(
                "{{\"m\":{}}}\n",
                obj(&format!("z{k}"), "[1,\"a\"]")
            ));
        }
        for seed in 1..20 {
            check(seed, input.as_bytes());
        }
    }
}
