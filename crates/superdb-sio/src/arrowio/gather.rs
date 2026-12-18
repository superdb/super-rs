//! Arrays of values picked from other arrays: the `take`, `interleave` and
//! `concat` of the Arrow writer.
//!
//! arrow-rs's kernels rebuild nested arrays with constructors that check
//! that a field that isn't nullable holds no nulls.  The arrays the writer
//! builds may fail that check where arrow-go's builders, which don't make
//! it, give the same layout: a dense union's nulls are those of its
//! children, so a union of a fused value (`bool|missing|{y:string}`, say)
//! has nulls in a field Go and Rust both write as not nullable.  Here
//! nested arrays are put together without that check, and only leaf
//! arrays go through arrow-rs's kernels, whose checks they always pass.

use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, GenericListArray, MapArray, OffsetSizeTrait, StructArray,
    UInt32Array, UnionArray, new_null_array,
};
use arrow_buffer::{NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, UnionMode};

/// A value to pick: a slot of one of the sources, or `None` for a null.
pub(crate) type Pick = Option<(usize, usize)>;

/// The array of type `dt` holding `picks` of `sources` (each of type
/// `dt`).  A null is made as arrow-go's `AppendNull` makes one: a null
/// struct has nulls in its fields, a null list is empty, a null
/// fixed-size list has nulls for its values, and a null dense union
/// value is a null of its first child.
pub(crate) fn gather(dt: &DataType, sources: &[&dyn Array], picks: &[Pick]) -> ArrayRef {
    match dt {
        DataType::Struct(fields) => {
            let cols = (0..fields.len())
                .map(|j| {
                    let children: Vec<&dyn Array> = sources
                        .iter()
                        .map(|s| s.as_struct().column(j).as_ref())
                        .collect();
                    gather(fields[j].data_type(), &children, picks)
                })
                .collect();
            let nulls = nulls(sources, picks);
            // SAFETY: each column has a value for each pick, of its field's
            // type.  Only the check of nulls in a field that isn't nullable
            // is skipped (see above).
            Arc::new(unsafe {
                StructArray::new_unchecked_with_length(fields.clone(), cols, nulls, picks.len())
            })
        }
        DataType::List(f) => {
            let lists: Vec<&GenericListArray<i32>> =
                sources.iter().map(|s| s.as_list::<i32>()).collect();
            let (offsets, values) = gather_lists(&lists, picks, f.data_type());
            // SAFETY: as for structs above; the offsets index `values`.
            Arc::new(unsafe {
                GenericListArray::<i32>::new_unchecked(
                    f.clone(),
                    offsets,
                    values,
                    nulls(sources, picks),
                )
            })
        }
        DataType::LargeList(f) => {
            let lists: Vec<&GenericListArray<i64>> =
                sources.iter().map(|s| s.as_list::<i64>()).collect();
            let (offsets, values) = gather_lists(&lists, picks, f.data_type());
            // SAFETY: as for lists above.
            Arc::new(unsafe {
                GenericListArray::<i64>::new_unchecked(
                    f.clone(),
                    offsets,
                    values,
                    nulls(sources, picks),
                )
            })
        }
        DataType::FixedSizeList(f, n) => {
            let lists: Vec<&FixedSizeListArray> =
                sources.iter().map(|s| s.as_fixed_size_list()).collect();
            let n = *n as usize;
            let mut child = Vec::with_capacity(picks.len() * n);
            for p in picks {
                match *p {
                    Some((s, i)) => {
                        let o = lists[s].value_offset_at(i);
                        child.extend((o..o + n).map(|k| Some((s, k))));
                    }
                    None => child.extend(std::iter::repeat_n(None, n)),
                }
            }
            let values: Vec<&dyn Array> = lists.iter().map(|l| l.values().as_ref()).collect();
            let values = gather(f.data_type(), &values, &child);
            // SAFETY: as for structs above; `values` holds `n` values for
            // each pick.
            Arc::new(unsafe {
                FixedSizeListArray::new_unchecked(
                    f.clone(),
                    n as i32,
                    values,
                    nulls(sources, picks),
                    picks.len(),
                )
            })
        }
        DataType::Map(entries, sorted) => {
            let maps: Vec<&MapArray> = sources.iter().map(|s| s.as_map()).collect();
            let mut offsets = Vec::with_capacity(picks.len() + 1);
            offsets.push(0i32);
            let mut child = Vec::new();
            for p in picks {
                if let Some((s, i)) = *p {
                    let o = maps[s].value_offsets();
                    let (start, end) = (o[i] as usize, o[i + 1] as usize);
                    child.extend((start..end).map(|k| Some((s, k))));
                }
                offsets.push(child.len() as i32);
            }
            let ents: Vec<&dyn Array> = maps.iter().map(|m| m.entries() as &dyn Array).collect();
            let ents = gather(entries.data_type(), &ents, &child);
            // SAFETY: as for lists above.
            Arc::new(unsafe {
                MapArray::new_unchecked(
                    entries.clone(),
                    OffsetBuffer::new_unchecked(offsets.into()),
                    ents.as_struct().clone(),
                    nulls(sources, picks),
                    *sorted,
                )
            })
        }
        DataType::Union(fields, UnionMode::Dense) => {
            let unions: Vec<&UnionArray> = sources.iter().map(|s| s.as_union()).collect();
            let first = fields.iter().next().map_or(0, |(id, _)| id);
            let slot = |id: i8| fields.iter().position(|(t, _)| t == id).unwrap_or(0);
            let mut child_picks: Vec<Vec<Pick>> = vec![Vec::new(); fields.len()];
            let mut type_ids = Vec::with_capacity(picks.len());
            let mut offsets = Vec::with_capacity(picks.len());
            for p in picks {
                let (id, pick) = match *p {
                    Some((s, i)) => {
                        let id = unions[s].type_id(i);
                        (id, Some((s, unions[s].value_offset(i))))
                    }
                    None => (first, None),
                };
                let c = &mut child_picks[slot(id)];
                type_ids.push(id);
                offsets.push(c.len() as i32);
                c.push(pick);
            }
            let children = fields
                .iter()
                .zip(&child_picks)
                .map(|((id, f), picks)| {
                    let ch: Vec<&dyn Array> = unions.iter().map(|u| u.child(id).as_ref()).collect();
                    gather(f.data_type(), &ch, picks)
                })
                .collect();
            // SAFETY: each type ID is a field's, and each offset indexes
            // that field's child.
            Arc::new(unsafe {
                UnionArray::new_unchecked(
                    fields.clone(),
                    type_ids.into(),
                    Some(offsets.into()),
                    children,
                )
            })
        }
        _ => gather_leaf(dt, sources, picks),
    }
}

/// The offsets of the lists of `picks` and the array of their values.
fn gather_lists<O: OffsetSizeTrait>(
    lists: &[&GenericListArray<O>],
    picks: &[Pick],
    child_type: &DataType,
) -> (OffsetBuffer<O>, ArrayRef) {
    let mut offsets = Vec::with_capacity(picks.len() + 1);
    offsets.push(O::zero());
    let mut child = Vec::new();
    for p in picks {
        if let Some((s, i)) = *p {
            let o = lists[s].value_offsets();
            let (start, end) = (o[i].as_usize(), o[i + 1].as_usize());
            child.extend((start..end).map(|k| Some((s, k))));
        }
        offsets.push(O::usize_as(child.len()));
    }
    let values: Vec<&dyn Array> = lists.iter().map(|l| l.values().as_ref()).collect();
    let values = gather(child_type, &values, &child);
    // SAFETY: the offsets start at 0 and never decrease.
    let offsets = unsafe { OffsetBuffer::new_unchecked(ScalarBuffer::from(offsets)) };
    (offsets, values)
}

/// The nulls of `picks`: a pick is null if it's `None` or picks a null.
fn nulls(sources: &[&dyn Array], picks: &[Pick]) -> Option<NullBuffer> {
    let valid = |p: &Pick| p.is_some_and(|(s, i)| sources[s].is_valid(i));
    if picks.iter().all(valid) {
        return None;
    }
    Some(NullBuffer::from_iter(picks.iter().map(valid)))
}

/// [`gather`] for an array with no children, through arrow-rs's kernels.
/// A `None` gets a zero value beneath its null, as arrow-go's builders
/// give.
fn gather_leaf(dt: &DataType, sources: &[&dyn Array], picks: &[Pick]) -> ArrayRef {
    if sources.is_empty() || picks.is_empty() {
        return new_null_array(dt, picks.len());
    }
    let has_null = picks.iter().any(Option::is_none);
    if !has_null && is_concatenation(sources, picks) {
        if let [s] = sources {
            return s.slice(0, s.len());
        }
        return arrow_select::concat::concat(sources).expect("concat");
    }
    if let [s] = sources {
        // A null's index is out of range, so take puts a zero beneath it.
        let values: Vec<u32> = picks
            .iter()
            .map(|p| p.map_or(u32::MAX, |(_, i)| i as u32))
            .collect();
        let valid: Vec<bool> = picks.iter().map(Option::is_some).collect();
        let index = UInt32Array::new(values.into(), Some(valid.into()));
        return arrow_select::take::take(*s, &index, None).expect("take");
    }
    let null = new_null_array(dt, 1);
    let mut all = sources.to_vec();
    all.push(null.as_ref());
    let n = sources.len();
    let index: Vec<(usize, usize)> = picks.iter().map(|p| p.unwrap_or((n, 0))).collect();
    arrow_select::interleave::interleave(&all, &index).expect("interleave")
}

/// Whether `picks` are each value of each source in order.
fn is_concatenation(sources: &[&dyn Array], picks: &[Pick]) -> bool {
    if picks.len() != sources.iter().map(|s| s.len()).sum::<usize>() {
        return false;
    }
    let mut it = picks.iter();
    sources
        .iter()
        .enumerate()
        .all(|(s, src)| (0..src.len()).all(|i| it.next().is_some_and(|p| *p == Some((s, i)))))
}
