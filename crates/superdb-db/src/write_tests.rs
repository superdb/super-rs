//! Tests of the lake's write path.  Go's only `db` unit test is
//! `TestSortComparator` (db/sortkey_test.go), ported here; the rest check
//! what tests/go_write.rs can't reach through Go: cancellation, a failing
//! pre-commit hook, the sorted writer's cuts, and concurrent commits.

use std::sync::Arc;

use superdb::{Context as Sctx, Value};
use superdb_compiler::optimizer::sortkey::{SortKey, SortKeys};
use superdb_dag::{Uuid, Which};
use superdb_runtime::context::Context;
use superdb_runtime::vio::VecPuller;
use superdb_vector::from_values;

use crate::commits::View;
use crate::extent::ValueCompare;
use crate::storage::{Engine, MockEngine, Uri};
use crate::writer::{Writer, compare_values};
use crate::{ErrorKind, Root, Table};

fn lake() -> (MockEngine, Root) {
    let mock = MockEngine::new();
    let engine: Arc<dyn Engine> = Arc::new(mock.clone());
    let root = Root::create(engine, Uri::parse("/lake").unwrap()).unwrap();
    (mock, root)
}

fn parse(sctx: &Sctx, s: &str) -> Value {
    superdb::sup::parse_value(sctx, s).unwrap()
}

fn puller(rctx: &Context, vals: &[&str]) -> VecPuller {
    let vals: Vec<Value> = vals.iter().map(|s| parse(&rctx.sctx, s)).collect();
    VecPuller::new(from_values(&rctx.sctx, &vals).into_iter().collect())
}

fn key(order: Which, path: &[&str]) -> SortKeys {
    vec![SortKey::new(
        order,
        path.iter().map(|s| s.to_string()).collect(),
    )]
}

/// The value at `path` in `v`, missing if it has none, as Go's row-based
/// `DottedExpr` with which tables were written gives it (a field of null
/// is null).
fn deref(v: &Value, path: &[&str]) -> Value {
    let mut v = v;
    for f in path {
        if *v.under() == Value::Null {
            return Value::Null;
        }
        match v.under().field(f) {
            Some(x) => v = x,
            None => return Value::Missing,
        }
    }
    v.clone()
}

/// Go's TestSortComparator: a table's sort order, including for values
/// without the sort key, is the order of the comparator Go's lister and
/// spans use (Go's row-based comparator, with which tables were written
/// before), so older objects merge correctly.
#[test]
fn sort_comparator() {
    let rctx = Context::new(Sctx::new());
    let vals: Vec<Value> = [
        "{a:1}",
        "{b:2}",
        "{a:null}",
        r#"{a:"x"}"#,
        "{a:some(3)}",
        "{a:none::int64}",
        "{a:{c:1}}",
        "{a:[1]}",
        "1",
        r#""s""#,
        "{a:2}",
        "{a:1.5}",
        "{a:{c:2},b:1}",
    ]
    .iter()
    .map(|s| parse(&rctx.sctx, s))
    .collect();
    for path in [&["a"][..], &["a", "c"][..]] {
        for order in [Which::Asc, Which::Desc] {
            let keys = key(order, path);
            let sam = ValueCompare::nulls_max(order);
            for a in &vals {
                for b in &vals {
                    let want = sam.compare(&deref(a, path), &deref(b, path));
                    let got = compare_values(&rctx, &keys, a, b);
                    assert_eq!(
                        want,
                        got,
                        "{} vs {} path {path:?} order {order:?}",
                        superdb::sup::format_value(a),
                        superdb::sup::format_value(b)
                    );
                }
            }
        }
    }
}

fn create(root: &Root, keys: SortKeys, object_cap: u64) -> Table {
    root.create_table("t", keys, object_cap, 2, None, false)
        .unwrap()
}

/// The values of the data objects of the branch's tip, by object.
fn objects(table: &Table) -> Vec<(u64, Value, Value)> {
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    let mut objects = crate::commits::to_objects(&table.snapshot(tip).unwrap().select_all());
    crate::data::sort_objects(&mut objects, table.order());
    objects
        .into_iter()
        .map(|o| (o.count, o.min, o.max))
        .collect()
}

#[test]
fn sorted_writer_cuts_between_keys() {
    let (_, root) = lake();
    let table = create(&root, key(Which::Asc, &["x"]), 3);
    let rctx = Context::new(Sctx::new());
    let mut w = Writer::new_sorted(&rctx, &table);
    // Sorted input in pieces, with runs of equal keys longer than the cap
    // and across pushes.
    for piece in [
        &["{x:1}", "{x:1}"][..],
        &["{x:1}", "{x:1}", "{x:2}"],
        &["{x:3}", "{x:3}", "{x:3}", "{x:4}", "{x:5}"],
        &["{x:5}", "{x:6}"],
    ] {
        let mut p = puller(&rctx, piece);
        superdb_runtime::vio::copy(&mut w, &mut p).unwrap();
    }
    w.close().unwrap();
    let got: Vec<(u64, Value, Value)> = w
        .objects()
        .iter()
        .map(|o| (o.count, o.min.clone(), o.max.clone()))
        .collect();
    let i = Value::Int64;
    assert_eq!(
        got,
        vec![
            (4, i(1), i(1)),
            (4, i(2), i(3)),
            (3, i(4), i(5)),
            (1, i(6), i(6))
        ]
    );
}

#[test]
fn writer_cuts_at_object_cap_and_orders_desc() {
    let (_, root) = lake();
    let table = create(&root, key(Which::Desc, &["x"]), 3);
    let rctx = Context::new(Sctx::new());
    let branch = table.open_branch_by_name("main").unwrap();
    let vals = [
        "{x:1}", "{x:5}", "{x:3}", "{x:null}", "{x:2}", "{y:1}", "{x:4}",
    ];
    for chunk in vals.chunks(2) {
        branch
            .load(&rctx, &mut puller(&rctx, chunk), "", "", "")
            .unwrap();
    }
    let i = Value::Int64;
    // Each load is an object (min, max); nulls (and missing keys) are
    // greatest, so first in descending order.
    assert_eq!(
        objects(&table),
        vec![
            (2, i(3), Value::Null),
            (2, i(2), Value::Null),
            (2, i(1), i(5)),
            (1, i(4), i(4)),
        ]
    );
    // One load of all of them is cut after the push that reaches the cap.
    let (_, root) = lake();
    let table = create(&root, key(Which::Desc, &["x"]), 3);
    let branch = table.open_branch_by_name("main").unwrap();
    let mut w = Writer::new(&rctx, &table);
    for chunk in vals.chunks(2) {
        superdb_runtime::vio::copy(&mut w, &mut puller(&rctx, chunk)).unwrap();
    }
    w.close().unwrap();
    let counts: Vec<u64> = w.objects().iter().map(|o| o.count).collect();
    assert_eq!(counts, vec![4, 3]);
    assert_eq!(w.stats().records_written, 7);
    assert_eq!(w.stats().objects_written, 2);
    drop(branch);
}

#[test]
fn canceled_load_leaves_nothing() {
    let (mock, root) = lake();
    let table = create(&root, key(Which::Asc, &["x"]), 2);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    rctx.cancel();
    let before = mock.keys();
    let e = branch
        .load(
            &rctx,
            &mut puller(&rctx, &["{x:1}", "{x:2}", "{x:3}"]),
            "",
            "",
            "",
        )
        .unwrap_err();
    assert_eq!(e.to_string(), "context canceled");
    assert_eq!(mock.keys(), before);
    assert_eq!(
        table.lookup_branch_by_name("main").unwrap().commit,
        Uuid::default()
    );
}

#[test]
fn failed_pre_commit_commits_nothing() {
    let (_, root) = lake();
    let table = create(&root, key(Which::Asc, &["x"]), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let mut hook = || Err(crate::Error::other("no"));
    let e = branch
        .load_with_pre_commit(
            &rctx,
            &mut puller(&rctx, &["{x:1}"]),
            "",
            "",
            "",
            Some(&mut hook),
        )
        .unwrap_err();
    assert_eq!(e.to_string(), "no");
    assert_eq!(
        table.lookup_branch_by_name("main").unwrap().commit,
        Uuid::default()
    );
    let mut called = 0;
    let mut hook = || {
        called += 1;
        Ok(())
    };
    branch
        .load_with_pre_commit(
            &rctx,
            &mut puller(&rctx, &["{x:1}"]),
            "",
            "",
            "",
            Some(&mut hook),
        )
        .unwrap();
    assert_eq!(called, 1);
    assert_eq!(objects(&table).len(), 1);
}

#[test]
fn concurrent_commits_all_land() {
    let dir = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(crate::storage::FileSystem::new());
    let uri = Uri::parse(dir.path().to_str().unwrap()).unwrap();
    let root = Root::create(engine.clone(), uri.clone()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let (writers, loads) = (4, 5);
    std::thread::scope(|s| {
        for w in 0..writers {
            let (engine, uri) = (engine.clone(), uri.clone());
            s.spawn(move || {
                // Each writer has its own Root, as separate processes do.
                let root = Root::open(engine, uri).unwrap();
                let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                let branch = table.open_branch_by_name("main").unwrap();
                for k in 0..loads {
                    let rctx = Context::new(Sctx::new());
                    let v = format!("{{x:{k},w:{w}}}");
                    branch
                        .load(&rctx, &mut puller(&rctx, &[&v]), "", "", "")
                        .unwrap();
                }
            });
        }
    });
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(objects(&table).len(), writers * loads);
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    assert_eq!(table.commits().path(tip).unwrap().len(), writers * loads);
}

#[test]
fn empty_branch_writes() {
    let (_, root) = lake();
    let table = create(&root, SortKeys::new(), 10);
    let branch = table.open_branch_by_name("main").unwrap();
    let rctx = Context::new(Sctx::new());
    let id = Uuid([1; 16]);
    // Deleting from, and reverting on, a branch with no commits.
    assert_eq!(
        branch.delete(&rctx, &[id], "", "").unwrap_err().to_string(),
        format!("{id}: commit object not found")
    );
    assert_eq!(
        branch.revert(&rctx, id, "", "").unwrap_err().to_string(),
        format!("commit not found: {id}")
    );
    assert_eq!(
        root.create_table("t", SortKeys::new(), 0, 0, None, false)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::TableExists
    );
}
