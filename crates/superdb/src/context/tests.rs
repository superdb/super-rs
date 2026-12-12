//! Tests that the context assigns type IDs as Go's `super.Context` does.
//! The expected IDs come from running the same sequence of calls against
//! the Go implementation (superdb/super at e57d93de1).

use super::*;
use crate::types::Field;

fn field(name: &str, ty: &Type) -> Field {
    Field::new(name, ty.clone())
}

#[test]
fn lookup_ids_match_go() {
    let c = Context::new();
    let rec = c.must_lookup_type_record(vec![field("a", &Type::INT64), field("b", &Type::STRING)]);
    let ids = |t: &Type| (t.type_id(), t.to_string());
    assert_eq!(ids(&rec), (48, "{a:int64,b:string}".into()));
    assert_eq!(c.lookup_type_array(&rec).type_id(), 49);
    assert_eq!(c.lookup_type_set(&Type::STRING).type_id(), 50);
    assert_eq!(c.lookup_type_map(&Type::STRING, &Type::INT64).type_id(), 51);
    let u1 = c.must_lookup_type_union(&[Type::STRING, Type::INT64]);
    assert_eq!(ids(&u1), (52, "int64|string".into()));
    let u2 = c.must_lookup_type_union(&[Type::INT64, Type::STRING]);
    assert_eq!(u2.type_id(), 52);
    assert_eq!(u1, u2);
    let e = c.lookup_type_enum(vec!["a".into(), "b".into()]);
    assert_eq!(e.type_id(), 53);
    assert_eq!(c.lookup_type_decimal(10, 2).type_id(), 54);
    assert_eq!(c.lookup_type_error(&Type::STRING).type_id(), 55);
    let foo = c.lookup_type_named("foo", &rec).unwrap();
    assert_eq!(foo.type_id(), 56);
    // A named type's ID() is its underlying type's.
    assert_eq!(foo.id(), 48);
    assert_eq!(c.lookup_type_named("foo", &rec).unwrap().type_id(), 56);
    assert_eq!(c.lookup_by_name("foo"), Some(foo));
    assert_eq!(c.lookup_type_option(&Type::INT64).type_id(), 57);
    assert_eq!(c.super_all().type_id(), 58);
    c.must_lookup_type_record(vec![field("y", &Type::INT8)]);
    // Every type looks up by its ID.
    for id in 48..=59 {
        assert_eq!(c.lookup_type(id).unwrap().type_id(), id);
    }
    assert!(c.lookup_type(60).is_err());
    assert_eq!(c.lookup_type(8).unwrap(), Type::INT64);
}

#[test]
fn named_rebinding_is_an_error() {
    let c = Context::new();
    c.lookup_type_named("foo", &Type::INT64).unwrap();
    match c.lookup_type_named("foo", &Type::STRING) {
        Err(Error::Redefined(name)) => assert_eq!(name, "foo"),
        r => panic!("{r:?}"),
    }
    assert_eq!(
        c.lookup_by_name("foo").unwrap().under(),
        &Type::INT64,
        "the first binding stands"
    );
}

#[test]
fn decode_and_translate_match_go() {
    let c2 = Context::new();
    let inner = c2.must_lookup_type_record(vec![field("y", &Type::INT16)]);
    let nested = c2.must_lookup_type_record(vec![field("x", &c2.lookup_type_array(&inner))]);
    let tv = encode_type_value(&nested).unwrap();

    // Decoding enters the children before their parents.
    let c3 = Context::new();
    let (t3, rest) = c3.decode_type_value(&tv).unwrap();
    assert!(rest.is_empty());
    assert_eq!(t3.type_id(), 50);
    assert_eq!(c3.lookup_type(48).unwrap().to_string(), "{y:int16}");
    assert_eq!(c3.lookup_type(49).unwrap().to_string(), "[{y:int16}]");

    // Translation into a context with types appends the new ones.
    let c = Context::new();
    for i in 0..12 {
        c.lookup_type_array(&c.lookup_type_set(&Type::Primitive(Primitive::from_id(i).unwrap())));
    }
    assert_eq!(c.n_types(), 24);
    let tr = c.translate_type(&nested).unwrap();
    assert_eq!(tr.type_id(), 48 + 24 + 2);
    assert_eq!(c.translate_type(&nested).unwrap().type_id(), tr.type_id());
    assert!(c.is_local(&tr));
    assert!(!c.is_local(&nested));
    // Types of different contexts with the same encoding are equal.
    assert_eq!(tr, nested);
}

/// The type value Go encodes for `type list={next:list|null}`.
const LIST_TV: &[u8] = &[
    0x37, 0x04, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x01, 0x04, 0x6e, 0x65, 0x78, 0x74, 0x34, 0x02, 0x38,
    0x04, 0x6c, 0x69, 0x73, 0x74, 0x25,
];

#[test]
fn recursive_named_types() {
    // Declared and bound as Go's DeclareTypeNamed and BindTypeNamed.
    let c = Context::new();
    let (list, patch) = c.declare_type_named("list").unwrap();
    let named = Type::Named(list.clone());
    let rec = c.must_lookup_type_record(vec![field("next", &c.nullable(&named))]);
    c.bind_type_named(patch.unwrap(), &list, &rec).unwrap();
    assert_eq!(named.type_id(), 48);
    assert_eq!(rec.type_id(), 50);
    assert_eq!(rec.to_string(), "{next:list|null}");
    assert_eq!(encode_type_value(&named).unwrap(), LIST_TV);

    // Decoded twice into one context and into another, the copies are
    // equal (comparing them must not recurse forever).
    let c5 = Context::new();
    let (a, _) = c5.decode_type_value(LIST_TV).unwrap();
    let (b, _) = c5.decode_type_value(LIST_TV).unwrap();
    assert_eq!(a.type_id(), 48);
    assert_eq!(b.type_id(), 48);
    let c6 = Context::new();
    let (d, _) = c6.decode_type_value(LIST_TV).unwrap();
    assert_eq!(a, b);
    assert_eq!(a, d);
    assert_eq!(d, named);
    assert_eq!(compare_types(&a, &d), std::cmp::Ordering::Equal);
    let hash = |t: &Type| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    };
    assert_eq!(hash(&a), hash(&d));
    assert_eq!(a.to_string(), "list");
    assert_eq!(format!("{a:?}"), format!("{d:?}"));
    let mut decls = Vec::new();
    crate::types::declare(&a, &mut Default::default(), &mut decls);
    assert_eq!(decls, ["type list={next:list|null}"]);
}

#[test]
fn bad_named_cycle() {
    // A name bound to itself (with no record in between) is an error.
    let c = Context::new();
    let (n, patch) = c.declare_type_named("loop").unwrap();
    let t = Type::Named(n.clone());
    assert!(c.bind_type_named(patch.unwrap(), &n, &t).is_err());
}

#[test]
fn option_of_none_type_value_is_an_error() {
    // Go's DecodeTypeValue panics on these.
    let c = Context::new();
    let none = Primitive::None.id() as u8;
    let missing = Primitive::Missing.id() as u8;
    for tv in [vec![58, none], vec![58, missing], vec![58, 58, 8]] {
        assert!(c.decode_type_value(&tv).is_err(), "{tv:?}");
    }
    assert_eq!(
        c.decode_type_value(&[58, 8]).unwrap().0.to_string(),
        "option(int64)"
    );
}
