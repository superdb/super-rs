//! A hash table that maps tuples of key values to dense key IDs (Go's
//! `vector/vhash`), the core of aggregation and of distinct aggregates.
//!
//! Go's table hashes each key position with a specialized key type
//! (numbers, bytes, records, ...) and probes with salted open addressing.
//! This one keys a `HashMap` by the tuple's serialized form, normalized as
//! Go's key types compare values, so it finds the same groups:
//!
//! * Values are equal when their serialized forms are, except that every
//!   NaN of a float type is equal to every other (Go's `newFloatKey` keys
//!   them all by Go's `math.NaN()`), at the top level and in the fields of
//!   records (Go's `recordKey`) and under named types (Go's `namedKey`).
//!   Elsewhere (in arrays, unions, ...) Go keys values by their serialized
//!   form (`scodeKey`), and so does this table.
//! * Key IDs are assigned in order of first appearance.  (Go assigns them
//!   in creation order, which is first appearance except when a probe hits
//!   a salt collision, which depends on Go's random hash seed.)

use std::collections::HashMap;

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Context, Primitive, Type, TypeView, view};
use superdb_vector::{Any, new_value_builder, value_at};

use crate::error::{Error, Result};

/// Go's `math.Float64bits(math.NaN())`, the NaN that keys every NaN.
const NAN_BITS: u64 = 0x7FF8000000000001;

/// A table of distinct key tuples (Go's `vhash.Table`).
pub struct Table {
    types: Vec<Type>,
    /// The normalized, serialized tuple of each key, by key ID.
    ids: HashMap<Vec<u8>, u32>,
    /// The normalized body of each stored key, by key position and key ID.
    keys: Vec<Vec<Vec<u8>>>,
    /// Per-call scratch.
    b: Builder,
    tuple: Vec<u8>,
    body: Vec<u8>,
}

impl Table {
    /// Returns an empty table for keys of `types` (Go's `NewTable`).
    pub fn new(types: Vec<Type>) -> Table {
        let keys = vec![Vec::new(); types.len()];
        Table {
            types,
            ids: HashMap::new(),
            keys,
            b: Builder::new(),
            tuple: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Returns the number of distinct keys in the table (Go's `Len`).
    pub fn len(&self) -> u32 {
        self.keys.first().map_or(0, |k| k.len() as u32)
    }

    /// Returns true if the table has no keys.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Looks up each row of `vecs`, one vector per key type and of that
    /// type, inserting the keys not already present.  Returns the key ID
    /// of each row and the number of keys created (Go's `FindOrInsert`).
    pub fn find_or_insert(&mut self, vecs: &[Any]) -> Result<(Vec<u32>, usize)> {
        if vecs.len() != self.types.len() {
            return Err(Error::new(format!(
                "internal error: vhash: got {} key vectors, table expects {}",
                vecs.len(),
                self.types.len()
            )));
        }
        let n = vecs.first().map_or(0, Any::len);
        for (i, vec) in vecs.iter().enumerate() {
            if vec.len() != n {
                return Err(Error::new(
                    "internal error: vhash: key vectors have different lengths",
                ));
            }
            if matches!(vec, Any::Dynamic(_)) || vec.typ() != self.types[i] {
                return Err(Error::new(format!(
                    "internal error: vhash: key {i} doesn't have type {}",
                    self.types[i]
                )));
            }
        }
        let before = self.len();
        let mut ids = Vec::with_capacity(n as usize);
        for row in 0..n {
            self.tuple.clear();
            for vec in vecs {
                let (typ, body) = value_at(&mut self.b, vec, row);
                self.body.clear();
                normalize(&typ, body, &mut self.body);
                scode::append(&mut self.tuple, &self.body);
            }
            let id = match self.ids.get(&self.tuple) {
                Some(&id) => id,
                None => {
                    let id = self.len();
                    if id == u32::MAX {
                        return Err(Error::new("vhash: too many keys"));
                    }
                    self.ids.insert(self.tuple.clone(), id);
                    // Split the tuple back into its bodies.
                    let mut it = scode::Iter::new(&self.tuple);
                    for k in self.keys.iter_mut() {
                        k.push(it.next_body().to_vec());
                    }
                    id
                }
            };
            ids.push(id);
        }
        Ok((ids, (self.len() - before) as usize))
    }

    /// Returns a vector of the stored keys at each key position, in key ID
    /// order (Go's `Keys`).
    pub fn keys(&self, sctx: &Context) -> Vec<Any> {
        self.types
            .iter()
            .zip(&self.keys)
            .map(|(typ, bodies)| {
                let mut b = new_value_builder(typ);
                for body in bodies {
                    b.write(body);
                }
                b.build(sctx)
            })
            .collect()
    }
}

/// Appends to `out` the body of a value of type `typ`, `body`, with each
/// float that Go's key types compare by value normalized: a NaN becomes
/// Go's NaN.
fn normalize(typ: &Type, body: &[u8], out: &mut Vec<u8>) {
    superdb_vector::stack::grow(|| match view(typ) {
        TypeView::Named(_, inner) => normalize(inner, body, out),
        TypeView::Primitive(p @ (Primitive::Float16 | Primitive::Float32 | Primitive::Float64))
            if !body.is_empty() && scode::decode_float(body).is_nan() =>
        {
            let nan = f64::from_bits(NAN_BITS);
            let enc = match p {
                Primitive::Float16 => scode::encode_float16(nan as f32),
                Primitive::Float32 => scode::encode_float32(nan as f32),
                _ => scode::encode_float64(nan),
            };
            out.extend_from_slice(&enc);
        }
        TypeView::Record(fields) if fields.iter().any(|f| has_float(&f.ty)) => {
            let mut it = scode::Iter::new(body);
            let mut b = Vec::new();
            for f in fields {
                if it.done() {
                    break;
                }
                b.clear();
                normalize(&f.ty, it.next_body(), &mut b);
                scode::append(out, &b);
            }
        }
        _ => out.extend_from_slice(body),
    })
}

/// Reports whether values of `typ` have floats that [`normalize`] looks
/// at.
fn has_float(typ: &Type) -> bool {
    superdb_vector::stack::grow(|| match view(typ) {
        TypeView::Named(_, inner) => has_float(inner),
        TypeView::Primitive(Primitive::Float16 | Primitive::Float32 | Primitive::Float64) => true,
        TypeView::Record(fields) => fields.iter().any(|f| has_float(&f.ty)),
        _ => false,
    })
}
