//! The union aggregate function (Go's `runtime/expr/agg/union.go` and
//! `runtime/sam/expr/agg/union.go`).

use std::collections::{HashMap, HashSet};

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, Kind};

use super::{AggFunc, TypedBytes, build_values, expand_container};
use crate::context::Context;
use crate::error::Result;

/// Go's `agg.MaxValueSize`: the most bytes of values a group's set holds.
const MAX_VALUE_SIZE: usize = 1024 * 1024 * 1024;

/// The set of the distinct values of each group (Go's `union`).
#[derive(Default)]
pub struct UnionAgg {
    unions: Vec<Union>,
}

/// One group's set (Go's sam `Union`).
#[derive(Default)]
struct Union {
    /// The types in order of arrival and the bodies of each.
    order: Vec<Type>,
    types: HashMap<Type, HashSet<Vec<u8>>>,
    size: usize,
}

impl Union {
    /// Go's `Update`.
    fn update(&mut self, typ: &Type, b: &[u8]) {
        let m = match self.types.get_mut(typ) {
            Some(m) => m,
            None => {
                self.order.push(typ.clone());
                self.types.entry(typ.clone()).or_default()
            }
        };
        if m.insert(b.to_vec()) {
            self.size += b.len();
            while self.size > MAX_VALUE_SIZE {
                // Go silently discards an entry (of its map's iteration
                // order) to keep the size limit.
                self.delete_one();
            }
        }
    }

    fn delete_one(&mut self) {
        let Some(typ) = self.order.first().cloned() else {
            self.size = 0;
            return;
        };
        let m = self.types.get_mut(&typ).expect("type in order");
        if let Some(key) = m.iter().next().cloned() {
            self.size -= key.len();
            m.remove(&key);
        }
        if m.is_empty() {
            self.types.remove(&typ);
            self.order.remove(0);
        }
    }

    /// Go's `Result`: a set of the values, of the union of their types if
    /// there are several.
    fn result(&self, rctx: &Context) -> TypedBytes {
        if self.order.is_empty() {
            return TypedBytes {
                typ: Type::NULL,
                body: Vec::new(),
            };
        }
        let sctx = &rctx.sctx;
        let mut b = Builder::new();
        let inner = if self.order.len() > 1 {
            let Some(union) = sctx.lookup_type_union(&self.order) else {
                return error(rctx, "union: values of incompatible types");
            };
            for typ in &self.order {
                let tag = union.union_tag(typ).unwrap_or(0);
                for v in &self.types[typ] {
                    scode::begin_union(&mut b, tag);
                    b.append(v);
                    b.end_container();
                }
            }
            union
        } else {
            let typ = &self.order[0];
            for v in &self.types[typ] {
                b.append(v);
            }
            typ.clone()
        };
        TypedBytes {
            typ: sctx.lookup_type_set(&inner),
            body: scode::normalize_set(b.bytes()),
        }
    }
}

fn error(rctx: &Context, msg: &str) -> TypedBytes {
    TypedBytes {
        typ: rctx.sctx.lookup_type_error(&Type::STRING),
        body: msg.as_bytes().to_vec(),
    }
}

impl AggFunc for UnionAgg {
    fn resize(&mut self, n: u32) {
        while (self.unions.len() as u32) < n {
            self.unions.push(Union::default());
        }
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        if matches!(vec, Any::Dynamic(_)) || vec.kind() == Kind::None {
            return;
        }
        let typ = vec.typ();
        let mut b = Builder::new();
        for (slot, &g) in groups.iter().enumerate() {
            let v = TypedBytes::at(&mut b, vec, slot as u32);
            self.unions[g as usize].update(&typ, &v.body);
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        if partial.kind() == Kind::Null {
            return Ok(());
        }
        let (elem_groups, values) = expand_container(groups, partial)?;
        let typ = values.typ();
        let mut b = Builder::new();
        for (slot, &g) in elem_groups.iter().enumerate() {
            let v = TypedBytes::at(&mut b, &values, slot as u32);
            let (typ, body) = match view(&typ) {
                TypeView::Union(types) => {
                    let (tag, body) = scode::untag(&v.body);
                    match types.get(tag) {
                        Some(t) => (t.clone(), body.to_vec()),
                        None => continue,
                    }
                }
                _ => (typ.clone(), v.body),
            };
            self.unions[g as usize].update(&typ, &body);
        }
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        let vals: Vec<TypedBytes> = self.unions.iter().map(|u| u.result(rctx)).collect();
        build_values(rctx, &vals)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }
}
