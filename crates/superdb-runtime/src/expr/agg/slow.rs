//! The slow path of sum, min and max (Go's `runtime/expr/agg/slow.go`
//! and the parts of `runtime/sam/expr/coerce` it uses).

use std::cmp::Ordering;

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Primitive, Type};
use superdb_vector::{Any, DynamicValueBuilder};

use super::{TypedBytes, compare_nan_last_f64, extend, numeric_state_type};
use crate::context::Context;
use crate::expr::coerce::{is_float, is_number, is_signed, is_unsigned};

/// A group's state: a number of a state type (see
/// [`numeric_state_type`]) or a string.
#[derive(Clone, Debug)]
pub(crate) enum SlowVal {
    Int(Type, i64),
    Uint(Type, u64),
    Float(Type, f64),
    Str(Vec<u8>),
}

impl SlowVal {
    fn typ(&self) -> Type {
        match self {
            SlowVal::Int(t, _) | SlowVal::Uint(t, _) | SlowVal::Float(t, _) => t.clone(),
            SlowVal::Str(_) => Type::STRING,
        }
    }

    fn is_str(&self) -> bool {
        matches!(self, SlowVal::Str(_))
    }

    fn to_typed(&self) -> TypedBytes {
        let body = match self {
            SlowVal::Int(_, v) => scode::encode_int(*v).to_vec(),
            SlowVal::Uint(_, v) => scode::encode_uint(*v).to_vec(),
            SlowVal::Float(t, v) => match t.under().primitive() {
                Some(Primitive::Float16) => scode::encode_float16(*v as f32).to_vec(),
                Some(Primitive::Float32) => scode::encode_float32(*v as f32).to_vec(),
                _ => scode::encode_float64(*v).to_vec(),
            },
            SlowVal::Str(b) => b.clone(),
        };
        TypedBytes {
            typ: self.typ(),
            body,
        }
    }

    /// Go's `toStateType`: the number converted to state type `typ`.
    fn to_state_type(&self, typ: &Type) -> SlowVal {
        if self.typ() == *typ {
            return self.clone();
        }
        let id = typ.id();
        if is_float(id) {
            let f = match self {
                SlowVal::Int(_, v) => *v as f64,
                SlowVal::Uint(_, v) => *v as f64,
                SlowVal::Float(_, v) => *v,
                SlowVal::Str(_) => 0.0,
            };
            SlowVal::Float(typ.clone(), f)
        } else if is_signed(id) {
            let i = match self {
                SlowVal::Int(_, v) => *v,
                SlowVal::Uint(_, v) => *v as i64,
                SlowVal::Float(_, v) => *v as i64,
                SlowVal::Str(_) => 0,
            };
            SlowVal::Int(typ.clone(), i)
        } else {
            let u = match self {
                SlowVal::Int(_, v) => *v as u64,
                SlowVal::Uint(_, v) => *v,
                SlowVal::Float(_, v) => *v as u64,
                SlowVal::Str(_) => 0,
            };
            SlowVal::Uint(typ.clone(), u)
        }
    }

    fn uint(&self) -> u64 {
        match self {
            SlowVal::Uint(_, v) => *v,
            SlowVal::Int(_, v) => *v as u64,
            SlowVal::Float(_, v) => *v as u64,
            SlowVal::Str(_) => 0,
        }
    }
}

/// How a slow path combines two non-null values of the same state type.
pub(crate) type Combine = fn(SlowVal, SlowVal) -> SlowVal;

/// Go's `slowMath`: the slow path for sum, min, and max, used once values
/// of different types (or partial errors) arrive.  Each group's state can
/// have its own type.  Numeric values are promoted as needed; a group
/// with both string and numeric values becomes an error.  Nulls, errors,
/// and values of other types are ignored.
pub(crate) struct SlowMath {
    combine: Combine,
    vals: Vec<Option<SlowVal>>,
    mixed: Vec<bool>,
    builder: Builder,
}

impl SlowMath {
    pub(crate) fn new(combine: Combine, n: u32) -> SlowMath {
        let mut s = SlowMath {
            combine,
            vals: Vec::new(),
            mixed: Vec::new(),
            builder: Builder::new(),
        };
        s.resize(n);
        s
    }

    pub(crate) fn resize(&mut self, n: u32) {
        extend(&mut self.vals, n);
        extend(&mut self.mixed, n);
    }

    /// Go's `load`: consumes the result of a fast path, a vector with one
    /// slot per group in which a null means the group has no value.
    pub(crate) fn load(&mut self, vec: &Any) {
        let groups: Vec<u32> = (0..vec.len()).collect();
        self.consume(&groups, vec);
    }

    pub(crate) fn consume(&mut self, groups: &[u32], vec: &Any) {
        for (slot, &g) in groups.iter().enumerate() {
            if !self.mixed[g as usize] {
                let val = TypedBytes::at(&mut self.builder, vec, slot as u32);
                self.consume_value(g, val);
            }
        }
    }

    fn consume_value(&mut self, g: u32, val: TypedBytes) {
        let Some(val) = val.under() else {
            return;
        };
        if val.typ == Type::NULL {
            return;
        }
        let id = val.typ.id();
        let val = if id == Primitive::String.id() {
            SlowVal::Str(val.body)
        } else {
            let Some(typ) = numeric_state_type(&val.typ) else {
                // Ignore errors and non-numeric types.
                return;
            };
            let Some(num) = number(&val) else {
                return;
            };
            num.to_state_type(&typ)
        };
        let g = g as usize;
        let Some(cur) = self.vals[g].take() else {
            self.vals[g] = Some(val);
            return;
        };
        if val.is_str() != cur.is_str() {
            self.mixed[g] = true;
            self.vals[g] = Some(cur);
            return;
        }
        let (cur, val) = if !val.is_str() && cur.typ() != val.typ() {
            let Some(pid) = promote(&cur, &val) else {
                // Skip values that can't be promoted (e.g., uint64
                // overflow).
                self.vals[g] = Some(cur);
                return;
            };
            let typ = state_type_of_id(pid);
            (cur.to_state_type(&typ), val.to_state_type(&typ))
        } else {
            (cur, val)
        };
        self.vals[g] = Some((self.combine)(cur, val));
    }

    /// Go's `markMixed`: marks groups as having mixed types, e.g., because
    /// a partial result for them is an error.
    pub(crate) fn mark_mixed(&mut self, groups: &[u32]) {
        for &g in groups {
            self.mixed[g as usize] = true;
        }
    }

    /// Go's `result`: the state of each group.  Groups with no values are
    /// null and string states are null unless `keep_strings`.
    pub(crate) fn result(&self, rctx: &Context, keep_strings: bool) -> Any {
        let sctx = &rctx.sctx;
        let mut b = DynamicValueBuilder::new();
        for (g, val) in self.vals.iter().enumerate() {
            match val {
                _ if self.mixed[g] => {
                    let msg = "mixture of string and numeric values";
                    b.write(&sctx.lookup_type_error(&Type::STRING), msg.as_bytes());
                }
                None => b.write(&Type::NULL, &[]),
                Some(SlowVal::Str(_)) if !keep_strings => b.write(&Type::NULL, &[]),
                Some(v) => {
                    let tb = v.to_typed();
                    b.write(&tb.typ, &tb.body);
                }
            }
        }
        if self.vals.is_empty() {
            return superdb_vector::Null::new(0).into();
        }
        b.build(sctx)
    }
}

/// The number of numeric value `val`, which is under any named type.
fn number(val: &TypedBytes) -> Option<SlowVal> {
    let id = val.typ.id();
    if !is_number(id) || val.typ.primitive().is_none() {
        return None;
    }
    Some(if is_float(id) {
        SlowVal::Float(val.typ.clone(), scode::decode_float(&val.body))
    } else if is_signed(id) {
        SlowVal::Int(val.typ.clone(), scode::decode_int(&val.body))
    } else {
        SlowVal::Uint(val.typ.clone(), scode::decode_uint(&val.body))
    })
}

/// The state type of the primitive type with ID `id`.
fn state_type_of_id(id: u32) -> Type {
    match Primitive::from_id(id) {
        Some(p) => numeric_state_type(&Type::Primitive(p)).unwrap_or(Type::FLOAT64),
        None => Type::FLOAT64,
    }
}

/// Go's `coerce.Promote` for two numbers of state types: the ID of the
/// type both promote to, or `None` if they can't be (an unsigned value too
/// large for int64 with a signed one).
fn promote(a: &SlowVal, b: &SlowVal) -> Option<u32> {
    let (mut aid, mut bid) = (a.typ().id(), b.typ().id());
    if aid == bid {
        return Some(aid);
    }
    if is_float(aid) {
        if !is_float(bid) {
            bid = promote_float(bid);
        }
    } else if is_float(bid) {
        aid = promote_float(aid);
    } else if is_signed(aid) {
        if is_unsigned(bid) {
            if b.uint() > i64::MAX as u64 {
                return None;
            }
            bid = promote_int(bid);
        }
    } else if is_signed(bid) && is_unsigned(aid) {
        if a.uint() > i64::MAX as u64 {
            return None;
        }
        aid = promote_int(aid);
    }
    Some(aid.max(bid))
}

/// Go's `promoteFloat`.
fn promote_float(id: u32) -> u32 {
    use Primitive::*;
    if [Uint8.id(), Uint16.id(), Int8.id(), Int16.id()].contains(&id) {
        Float16.id()
    } else if [Uint32.id(), Int32.id()].contains(&id) {
        Float32.id()
    } else {
        Float64.id()
    }
}

/// Go's `promoteInt`.
fn promote_int(id: u32) -> u32 {
    use Primitive::*;
    match Primitive::from_id(id) {
        Some(Uint8) => Int8.id(),
        Some(Uint16) => Int16.id(),
        Some(Uint32) => Int32.id(),
        Some(Uint64) => Int64.id(),
        Some(Uint128) => Int128.id(),
        _ => id,
    }
}

/// Go's `sumValues`.
pub(crate) fn sum_values(a: SlowVal, b: SlowVal) -> SlowVal {
    match (a, b) {
        (SlowVal::Float(t, x), SlowVal::Float(_, y)) => SlowVal::Float(t, x + y),
        (SlowVal::Int(t, x), SlowVal::Int(_, y)) => SlowVal::Int(t, x.wrapping_add(y)),
        (SlowVal::Uint(t, x), SlowVal::Uint(_, y)) => SlowVal::Uint(t, x.wrapping_add(y)),
        // Strings don't sum.
        (a, _) => a,
    }
}

/// Go's `minMaxValues(-1)`.
pub(crate) fn min_values(a: SlowVal, b: SlowVal) -> SlowVal {
    min_max(a, b, -1)
}

/// Go's `minMaxValues(1)`.
pub(crate) fn max_values(a: SlowVal, b: SlowVal) -> SlowVal {
    min_max(a, b, 1)
}

/// Keeps `b` if it compares to `a` as `sign` and `a` otherwise.
fn min_max(a: SlowVal, b: SlowVal, sign: i32) -> SlowVal {
    let c = match (&a, &b) {
        (SlowVal::Float(_, x), SlowVal::Float(_, y)) => compare_nan_last_f64(*y, *x),
        (SlowVal::Int(_, x), SlowVal::Int(_, y)) => ord(y.cmp(x)),
        (SlowVal::Uint(_, x), SlowVal::Uint(_, y)) => ord(y.cmp(x)),
        (SlowVal::Str(x), SlowVal::Str(y)) => ord(y.cmp(x)),
        _ => 0,
    };
    if c == sign { b } else { a }
}

fn ord(o: Ordering) -> i32 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}
