//! Tests of the S3 engine against rustfs (Go's S3 ztests use it too).
//! Each test starts its own server; without rustfs (see
//! `superdb_testutil::rustfs::find`) they pass without checking anything.

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use superdb::Context as Sctx;
use superdb_dag::Which;
use superdb_runtime::context::Context;
use superdb_testutil::rustfs::{self, Rustfs};

use crate::storage::{
    Engine, ErrorKind, Router, S3Config, S3Engine, Scheme, SeekableReader, Uri, get, put,
};
use crate::write_tests::{create, key, objects, puller, values};
use crate::{Root, journal};

const BUCKET: &str = "bucket";

/// A rustfs with a bucket, and an engine for it.
fn server() -> Option<(Rustfs, Arc<S3Engine>)> {
    let Some(fs) = Rustfs::start() else {
        eprintln!("skipping: no rustfs (see superdb_testutil::rustfs)");
        return None;
    };
    fs.create_bucket(BUCKET);
    let engine = S3Engine::with_config(S3Config {
        endpoint: Some(fs.endpoint()),
        access_key: Some((rustfs::ACCESS_KEY.into(), rustfs::SECRET_KEY.into())),
        region: Some(rustfs::REGION.into()),
    });
    Some((fs, Arc::new(engine)))
}

fn u(key: &str) -> Uri {
    Uri::parse(&format!("s3://{BUCKET}/{key}")).unwrap()
}

/// The multipart uploads in progress in the bucket.
fn uploads(fs: &Rustfs) -> usize {
    let body = fs.curl(&[], &format!("{BUCKET}?uploads")).unwrap();
    String::from_utf8_lossy(&body).matches("<Upload>").count()
}

/// Bytes that differ at every offset, so a read from the wrong offset
/// shows.
fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8 ^ (i / 251) as u8).collect()
}

#[test]
fn objects_round_trip() {
    let Some((_fs, e)) = server() else { return };
    let e = &*e;
    assert!(!e.exists(&u("a/x")).unwrap());
    let err = e.get(&u("a/x")).err().unwrap();
    assert_eq!(err.kind(), ErrorKind::NotExist);
    assert_eq!(err.to_string(), "file does not exist");
    put(e, &u("a/x"), b"hello").unwrap();
    assert!(e.exists(&u("a/x")).unwrap());
    assert_eq!(get(e, &u("a/x")).unwrap(), b"hello");
    assert_eq!(e.size(&u("a/x")).unwrap(), 5);
    // An empty object.
    put(e, &u("a/empty"), b"").unwrap();
    assert_eq!(get(e, &u("a/empty")).unwrap(), b"");
    // Replacing.
    put(e, &u("a/x"), b"bye").unwrap();
    assert_eq!(get(e, &u("a/x")).unwrap(), b"bye");
    // Delete, and a missing object.
    e.delete(&u("a/x")).unwrap();
    assert_eq!(e.delete(&u("a/x")).unwrap_err().kind(), ErrorKind::NotExist);
    assert_eq!(e.size(&u("a/x")).unwrap_err().kind(), ErrorKind::NotExist);
}

#[test]
fn list_and_delete_by_prefix() {
    let Some((_fs, e)) = server() else { return };
    let e = &*e;
    for k in ["d/b", "d/a", "d/sub/x", "d/sub/y", "d/c/z", "dd/q", "d2"] {
        put(e, &u(k), k.as_bytes()).unwrap();
    }
    let names = |k: &str| -> Vec<(String, u64)> {
        e.list(&u(k))
            .unwrap()
            .into_iter()
            .map(|i| (i.name, i.size))
            .collect()
    };
    let want: Vec<(String, u64)> = vec![
        ("a".into(), 3),
        ("b".into(), 3),
        ("c".into(), 0),
        ("sub".into(), 0),
    ];
    assert_eq!(names("d"), want);
    assert_eq!(names("d/"), want);
    assert_eq!(names("nothing"), vec![]);
    let root: Vec<String> = e
        .list(&Uri::parse(&format!("s3://{BUCKET}")).unwrap())
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert_eq!(root, ["d", "d2", "dd"]);
    // A prefix ends at a path element: d doesn't take dd or d2.
    e.delete_by_prefix(&u("d")).unwrap();
    assert_eq!(names("d"), vec![]);
    assert!(e.exists(&u("dd/q")).unwrap());
    assert!(e.exists(&u("d2")).unwrap());
    // A key itself, and a missing prefix.
    e.delete_by_prefix(&u("d2")).unwrap();
    assert!(!e.exists(&u("d2")).unwrap());
    e.delete_by_prefix(&u("missing")).unwrap();
}

#[test]
fn large_objects_upload_in_parts_and_read_by_range() {
    let Some((fs, e)) = server() else { return };
    let e = &*e;
    let data = pattern(23 << 20 | 12345);
    let mut w = e.put(&u("big")).unwrap();
    // Odd-sized writes, so parts are cut mid-write.
    for c in data.chunks(1_000_003) {
        w.write_all(c).unwrap();
    }
    assert!(!e.exists(&u("big")).unwrap(), "visible before close");
    w.close().unwrap();
    assert_eq!(uploads(&fs), 0);
    assert_eq!(e.size(&u("big")).unwrap(), data.len() as u64);
    assert!(get(e, &u("big")).unwrap() == data);

    let r = e.get(&u("big")).unwrap();
    assert_eq!(r.size().unwrap(), data.len() as u64);
    let mut buf = vec![0; 100_000];
    let off = 7 << 20;
    assert_eq!(r.read_at(&mut buf, off as u64).unwrap(), buf.len());
    assert!(buf == data[off..off + buf.len()]);
    // At the end, read_at returns what's left.
    let off = data.len() - 10;
    assert_eq!(r.read_at(&mut buf, off as u64).unwrap(), 10);
    assert_eq!(&buf[..10], &data[off..]);
    assert_eq!(r.read_at(&mut buf, data.len() as u64).unwrap(), 0);

    // Seeking, as BSUP and Parquet readers do.
    let mut s = SeekableReader::new(e.get(&u("big")).unwrap()).unwrap();
    let mut b = [0u8; 1000];
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[..1000]);
    s.seek(SeekFrom::End(-1000)).unwrap();
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[data.len() - 1000..]);
    s.seek(SeekFrom::Start(12 << 20)).unwrap();
    s.seek(SeekFrom::Current(5)).unwrap();
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[(12 << 20) + 5..(12 << 20) + 1005]);
    assert_eq!(s.read(&mut []).unwrap(), 0);
    s.seek(SeekFrom::End(0)).unwrap();
    assert_eq!(s.read(&mut b).unwrap(), 0);
}

#[test]
fn dropped_writers_publish_nothing_and_abort_uploads() {
    let Some((fs, e)) = server() else { return };
    let e = &*e;
    put(e, &u("old"), b"old").unwrap();
    // Small: nothing was sent.
    let mut w = e.put(&u("old")).unwrap();
    w.write_all(b"new").unwrap();
    drop(w);
    // Large: parts were sent, and the upload is aborted.
    let mut w = e.put(&u("old")).unwrap();
    w.write_all(&pattern(12 << 20)).unwrap();
    assert_eq!(uploads(&fs), 1);
    w.abort();
    assert_eq!(uploads(&fs), 0);
    assert_eq!(get(e, &u("old")).unwrap(), b"old");
    let mut w = e.put(&u("new")).unwrap();
    w.write_all(&pattern(12 << 20)).unwrap();
    drop(w);
    assert_eq!(uploads(&fs), 0);
    assert!(!e.exists(&u("new")).unwrap());
}

#[test]
fn put_if_not_exists_is_exclusive() {
    let Some((_fs, e)) = server() else { return };
    let e = &*e;
    e.put_if_not_exists(&u("j/1"), b"first").unwrap();
    let err = e.put_if_not_exists(&u("j/1"), b"second").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Exists);
    assert_eq!(get(e, &u("j/1")).unwrap(), b"first");
    // Of many racing writers, one wins each key.
    for k in 2..6 {
        let key = format!("j/{k}");
        let wins: Vec<usize> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..16)
                .map(|i| {
                    let key = key.clone();
                    s.spawn(move || {
                        match e.put_if_not_exists(&u(&key), format!("{i}").as_bytes()) {
                            Ok(()) => Some(i),
                            Err(err) => {
                                assert_eq!(err.kind(), ErrorKind::Exists, "{err}");
                                None
                            }
                        }
                    })
                })
                .collect();
            hs.into_iter().filter_map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(wins.len(), 1, "{key}: {wins:?}");
        assert_eq!(get(e, &u(&key)).unwrap(), format!("{}", wins[0]).as_bytes());
    }
}

/// Go's S3 journal race (Go issues #2686 and #2546): of writers committing
/// to one branch at once, none loses a commit that it was told succeeded,
/// or overwrites another's, because journal entries are written with
/// `If-None-Match: *`.  (A writer that loses the race for the branch tip
/// ten times gives up with Go's "commit failed" error, as on files; that
/// commit isn't in the lake, which is what the writer was told.)
#[test]
fn concurrent_commits_to_one_branch_all_land() {
    let Some((_fs, e)) = server() else { return };
    let mut router = Router::new();
    router.set(Scheme::S3, e);
    let engine: Arc<dyn Engine> = Arc::new(router);
    let uri = u("lake");
    let root = Root::create(engine.clone(), uri.clone()).unwrap();
    create(&root, key(Which::Asc, &["x"]), 10);
    let (writers, loads) = (4, 8);
    let committed: Vec<String> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..writers)
            .map(|w| {
                let (engine, uri) = (engine.clone(), uri.clone());
                s.spawn(move || {
                    // Each writer has its own Root, as separate processes do.
                    let root = Root::open(engine, uri).unwrap();
                    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
                    let branch = table.open_branch_by_name("main").unwrap();
                    let mut committed = Vec::new();
                    for k in 0..loads {
                        let rctx = Context::new(Sctx::new());
                        let v = format!("{{x:{k},w:{w}}}");
                        match branch.load(&rctx, &mut puller(&rctx, &[&v]), "", "", "") {
                            Ok(_) => committed.push(v),
                            Err(e) => assert!(e.to_string().ends_with("commit failed"), "{e}"),
                        }
                    }
                    committed
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    assert!(committed.len() >= loads, "too few commits: {committed:?}");
    let table = root.open_table(root.table_id("t").unwrap()).unwrap();
    assert_eq!(objects(&table).len(), committed.len());
    let tip = table.lookup_branch_by_name("main").unwrap().commit;
    assert_eq!(table.commits().path(tip).unwrap().len(), committed.len());
    let mut got = values(&table, "main");
    got.sort();
    let mut want = committed.clone();
    want.sort();
    assert_eq!(got, want);
    // The branch journal has an entry for the branch's creation and one
    // per commit, and no more: an overwritten entry would leave a commit
    // in the journal's count but not in the branch's history.
    let q = journal::Queue::open(
        engine.clone(),
        uri.join(&format!("{}", table.id())).join("branches"),
    )
    .unwrap();
    assert_eq!(q.read_head().unwrap() as usize, committed.len() + 1);
}
