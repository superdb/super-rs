//! Writing vectors to a BSUP writer's column frames without making values
//! of them.
//!
//! Go's `bsup.ColumnWriter` copies each vector it's pushed into a
//! `vbuild.DynamicBuilder` and encodes the built vectors (`bsup/writer.go`,
//! `bsup/encoder.go`).  The Rust BSUP writer, in the `superdb` crate, which
//! can't see vectors, gathers values into columns; [`write_vector`] appends
//! a vector's values to those columns directly (see
//! `superdb::bsup::Writer::write_columns`), which encodes them as writing
//! each value would, at a fraction of the cost.  Values it doesn't
//! handle part by part (sets and maps whose values have more than one
//! element, whose elements are sorted; type values; values of super and
//! ref types; networks and `float16`s) are appended as values, and so is
//! everything if the writer can't take columns.

use std::io::Write;

use superdb::bsup::{ColumnParts, ColumnRef, Writer};
use superdb::{Result, TypeDefsEncoder};

use crate::scode::{self, Builder};
use crate::types::{Primitive, Type, TypeView, view};
use crate::{Any, to_value};

/// Writes the values of `vec` to `w`, as writing each value with
/// `write_value` would (see `superdb::bsup::Writer::write_columns` for
/// the frame's ends).
pub fn write_vector<W: Write>(w: &mut Writer<W>, vec: &Any) -> Result<()> {
    let n = vec.len();
    if n == 0 {
        return Ok(());
    }
    let mut b = Builder::new();
    let written = match vec {
        Any::Dynamic(d) => {
            let types: Vec<Type> = d.values.iter().map(Any::typ).collect();
            // A type's values are appended to its column in one go, so the
            // values of a type must be in one vector, as Go merges them.
            let distinct = types
                .iter()
                .enumerate()
                .all(|(i, t)| !types[..i].contains(t));
            distinct
                && w.write_columns(&types, &d.tags, |i, col, types| {
                    append(col, &d.values[i], None, types, &mut b)
                })?
        }
        _ if matches!(base(vec), Any::Dynamic(_)) => false,
        _ => {
            let tags = vec![0; n as usize];
            w.write_columns(&[vec.typ()], &tags, |_, col, types| {
                append(col, vec, None, types, &mut b)
            })?
        }
    };
    if !written {
        for slot in 0..n {
            w.write_value(&to_value(vec, slot)?)?;
        }
    }
    Ok(())
}

/// The vector under any views, constants, dicts and no-rips.
fn base(mut vec: &Any) -> &Any {
    loop {
        vec = match vec {
            Any::Const(c) => &c.any,
            Any::Dict(d) => &d.any,
            Any::View(v) => &v.any,
            Any::NoRip(r) => &r.any,
            _ => return vec,
        }
    }
}

/// The slots of a vector to append: all of them in order (`None`) or
/// those listed.
type Sel<'a> = Option<&'a [u32]>;

/// The selected slots of a vector of `n` values.
fn slots(sel: Sel<'_>, n: u32) -> impl Iterator<Item = u32> + '_ {
    let (all, list) = match sel {
        None => (Some(0..n), None),
        Some(s) => (None, Some(s.iter().copied())),
    };
    all.into_iter().flatten().chain(list.into_iter().flatten())
}

/// Appends the selected values of `vec`, whose type is `col`'s.
fn append(
    mut col: ColumnRef<'_>,
    vec: &Any,
    sel: Sel,
    types: &mut TypeDefsEncoder,
    b: &mut Builder,
) -> Result<()> {
    let n = sel.map_or(vec.len() as usize, <[u32]>::len);
    if n == 0 {
        return Ok(());
    }
    crate::stack::grow(|| {
        // Wrappers select from the vectors they wrap.
        let index: Vec<u32> = match vec {
            Any::Const(c) => return append(col, &c.any, Some(&vec![0; n]), types, b),
            Any::Dict(d) => slots(sel, vec.len())
                .map(|s| u32::from(d.index[s as usize]))
                .collect(),
            Any::View(v) => slots(sel, vec.len()).map(|s| v.index[s as usize]).collect(),
            Any::NoRip(r) => return append(col, &r.any, sel, types, b),
            _ => {
                if !append_parts(&mut col, vec, sel, n, types, b)? {
                    for s in slots(sel, vec.len()) {
                        col.append_value(&to_value(vec, s)?, types)?;
                    }
                }
                return Ok(());
            }
        };
        let inner = match vec {
            Any::Dict(d) => &d.any,
            Any::View(v) => &v.any,
            _ => unreachable!(),
        };
        append(col, inner, Some(&index), types, b)
    })
}

/// Appends the `n` selected values of `vec` part by part, or returns false
/// having appended nothing if they're to be appended as values.
fn append_parts(
    col: &mut ColumnRef<'_>,
    vec: &Any,
    sel: Sel,
    n: usize,
    types: &mut TypeDefsEncoder,
    b: &mut Builder,
) -> Result<bool> {
    let len = vec.len();
    match (col.reborrow().parts(), vec) {
        (ColumnParts::Ints(vals), Any::Int(v)) => match sel {
            None => vals.extend(v.values.iter().map(|&x| x as u64)),
            Some(s) => vals.extend(s.iter().map(|&k| v.values[k as usize] as u64)),
        },
        (ColumnParts::Ints(vals), Any::Uint(v)) => match sel {
            None => vals.extend_from_slice(&v.values),
            Some(s) => vals.extend(s.iter().map(|&k| v.values[k as usize])),
        },
        (ColumnParts::Enum(vals), Any::Enum(e)) => {
            vals.extend(slots(sel, len).map(|k| e.uint.values[k as usize]));
        }
        (ColumnParts::Floats(vals), Any::Float(v)) => {
            // A float32 is serialized, and so is a value, as an f32.
            let f32s = matches!(view(&v.typ), TypeView::Primitive(Primitive::Float32));
            match (sel, f32s) {
                (None, false) => vals.extend_from_slice(&v.values),
                (_, false) => vals.extend(slots(sel, len).map(|k| v.values[k as usize])),
                (_, true) => {
                    vals.extend(slots(sel, len).map(|k| f64::from(v.values[k as usize] as f32)))
                }
            }
        }
        (ColumnParts::Bools(vals), Any::Bool(v)) => {
            vals.extend(slots(sel, len).map(|k| v.bits.is_set(k)));
        }
        (ColumnParts::Bytes(mut col), Any::Bytes(_) | Any::String(_)) => {
            let table = match vec {
                Any::Bytes(v) => v.table(),
                Any::String(v) => v.table(),
                _ => unreachable!(),
            };
            let (offsets, bytes) = table.slices();
            match sel {
                None => {
                    let start = offsets[0] as usize;
                    let end = offsets[len as usize] as usize;
                    col.extend(&offsets[..=len as usize], &bytes[start..end])?
                }
                Some(s) => {
                    for &k in s {
                        col.push(table.bytes(k))?;
                    }
                }
            }
        }
        (ColumnParts::Bytes(mut col), Any::Uuid(v)) => {
            for k in slots(sel, len) {
                col.push(&v.values[k as usize])?;
            }
        }
        (ColumnParts::Bytes(mut col), Any::Ip(_)) => {
            for k in slots(sel, len) {
                b.truncate();
                vec.serialize(b, k);
                col.push(scode::body(b.bytes()))?;
            }
        }
        (ColumnParts::Unit(count), Any::Null(_) | Any::Missing(_) | Any::None(_)) => *count += n,
        (ColumnParts::Record { len: rlen, fields }, Any::Record(r)) => {
            if fields.len() != r.fields.len() {
                return Ok(false);
            }
            *rlen += n;
            for (f, v) in fields.into_iter().zip(&r.fields) {
                append(f, v, sel, types, b)?;
            }
        }
        (
            ColumnParts::List {
                set,
                mut lens,
                elems,
            },
            Any::Array(_) | Any::Set(_),
        ) => {
            let (offsets, values) = match vec {
                Any::Array(a) => (&a.offsets, &a.values),
                Any::Set(a) => (&a.offsets, &a.values),
                _ => unreachable!(),
            };
            // The elements of a set with more than one are sorted.
            if set && slots(sel, len).any(|k| row_len(offsets, k) > 1) {
                return Ok(false);
            }
            let esel = list_lens(&mut lens, offsets, sel, len, values.len())?;
            append(elems, values, esel.as_deref(), types, b)?;
        }
        (
            ColumnParts::Map {
                mut lens,
                keys,
                vals,
            },
            Any::Map(m),
        ) => {
            // The entries of a map with more than one are sorted.
            if slots(sel, len).any(|k| row_len(&m.offsets, k) > 1) {
                return Ok(false);
            }
            let esel = list_lens(&mut lens, &m.offsets, sel, len, m.keys.len())?;
            append(keys, &m.keys, esel.as_deref(), types, b)?;
            append(vals, &m.values, esel.as_deref(), types, b)?;
        }
        (ColumnParts::Union { tags, members }, Any::Union(u)) => {
            let type_tags = u.type_tags();
            if members.len() != crate::types::union_types(&u.typ).len() {
                return Ok(false);
            }
            let utags = u.tags();
            let mut subsel: Vec<Vec<u32>> = vec![Vec::new(); u.values().len()];
            let fwd = u.forward_tag_map();
            for k in slots(sel, len) {
                let t = utags[k as usize] as usize;
                tags.push(type_tags[t] as u32);
                subsel[t].push(fwd[k as usize]);
            }
            let mut members: Vec<Option<ColumnRef>> = members.into_iter().map(Some).collect();
            for (i, v) in u.values().iter().enumerate() {
                if subsel[i].is_empty() {
                    continue;
                }
                let col = members[type_tags[i]].take().expect("one vector per member");
                // All the values of a vector, in order, needn't be listed.
                let s = (sel.is_some() || subsel[i].len() != v.len() as usize)
                    .then_some(subsel[i].as_slice());
                append(col, v, s, types, b)?;
            }
        }
        (ColumnParts::Error(inner), Any::Error(e)) => append(inner, &e.vals, sel, types, b)?,
        (ColumnParts::Named(inner), Any::Named(v)) => append(inner, &v.any, sel, types, b)?,
        (ColumnParts::Option { tags, nones, inner }, Any::Option(o)) => {
            match (&o.any, base(&o.any)) {
                (_, Any::None(_)) => {
                    tags.extend(std::iter::repeat_n(1, n));
                    *nones += n;
                }
                (Any::Dynamic(d), _) => {
                    let (Some(Any::None(_)), 2) = (d.values.get(1), d.values.len()) else {
                        return Ok(false);
                    };
                    let fwd = d.forward_tag_map();
                    let mut some = Vec::with_capacity(n);
                    for k in slots(sel, len) {
                        let t = d.tags[k as usize];
                        tags.push(t);
                        match t {
                            0 => some.push(fwd[k as usize]),
                            _ => *nones += 1,
                        }
                    }
                    append(inner, &d.values[0], Some(&some), types, b)?;
                }
                (_, Any::Dynamic(_)) => return Ok(false),
                _ => {
                    tags.extend(std::iter::repeat_n(0, n));
                    append(inner, &o.any, sel, types, b)?;
                }
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// The number of elements of value `k` of a vector of lists.
fn row_len(offsets: &[u32], k: u32) -> u32 {
    offsets[k as usize + 1] - offsets[k as usize]
}

/// Appends the lengths of the selected values of a vector of `len` lists
/// with `offsets` into a vector of `n` elements, and returns the
/// selection of the elements.
fn list_lens(
    lens: &mut superdb::bsup::ListLens<'_>,
    offsets: &[u32],
    sel: Sel,
    len: u32,
    n: u32,
) -> Result<Option<Vec<u32>>> {
    for k in slots(sel, len) {
        lens.push(row_len(offsets, k) as usize)?;
    }
    if sel.is_none() && offsets[0] == 0 && offsets[len as usize] == n {
        return Ok(None);
    }
    Ok(Some(
        slots(sel, len)
            .flat_map(|k| offsets[k as usize]..offsets[k as usize + 1])
            .collect(),
    ))
}
