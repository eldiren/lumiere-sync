//! Focused tests for S3-specific behaviour, against the in-process server.

mod common;

use bytes::Bytes;
use common::{ACCESS_KEY, MIN_PART, SECRET_KEY, TestServer};
use futures::{StreamExt, TryStreamExt};
use ls_backend_s3::S3Backend;
use ls_testkit::{payload, vp};
use ls_vfs::*;
use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PS: usize = MIN_PART as usize;

fn md5_hex(d: &[u8]) -> String {
    Md5::digest(d).iter().map(|b| format!("{b:02x}")).collect()
}

fn opts(size: usize) -> WriteOptions {
    WriteOptions { size: Some(size as u64), overwrite: true, ..Default::default() }
}

async fn put(b: &S3Backend, path: &str, data: &Bytes, o: WriteOptions) -> Entry {
    write_all(b, &vp(path), data.clone(), o).await.unwrap()
}

#[tokio::test]
async fn multipart_resume_uses_list_parts() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    let data = payload(PS * 4 + 999, 7); // five parts
    let p = vp("dir/resumed.bin");

    let w = b.begin_write(&p, opts(data.len())).await.unwrap();
    assert_eq!(w.layout(), WriteLayout::Parts { part_size: MIN_PART });
    assert!(w.completed().is_empty());
    // Parts 3, 1 and 2, out of order.
    for i in [2usize, 0, 1] {
        w.write_at((i * PS) as u64, data.slice(i * PS..(i + 1) * PS)).await.unwrap();
    }
    w.sync().await.unwrap();
    let state = w.resume_state().expect("multipart writers are resumable");
    assert_eq!(state["key"], "dir/resumed.bin");
    assert_eq!(state["part_size"], MIN_PART);
    assert!(state["upload_id"].is_string());
    w.abort(true).await.unwrap();
    assert_eq!(server.s3.pending_uploads("bkt"), 1, "abort(true) must keep the upload");
    assert!(stat_opt(&b, &p).await.unwrap().is_none());

    let before = server.s3.calls("ListParts");
    let w = b.begin_write(&p, WriteOptions { resume: Some(state.clone()), ..opts(data.len()) }).await.unwrap();
    // The server pages two parts at a time, so three parts need two calls.
    assert_eq!(server.s3.calls("ListParts") - before, 2);
    assert_eq!(server.s3.calls("CreateMultipartUpload"), 1, "resume must not start a new upload");
    let mut held = w.completed();
    held.sort_by_key(|r| r.start);
    let ps = MIN_PART;
    assert_eq!(held, vec![0..ps, ps..2 * ps, 2 * ps..3 * ps]);
    assert_eq!(w.layout(), WriteLayout::Parts { part_size: MIN_PART });
    w.write_at((4 * PS) as u64, data.slice(4 * PS..)).await.unwrap();
    w.write_at((3 * PS) as u64, data.slice(3 * PS..4 * PS)).await.unwrap();
    let e = w.finish().await.unwrap();
    assert_eq!(e.size, data.len() as u64);
    assert_eq!(read_all(&b, &p).await.unwrap(), data);
    assert_eq!(server.s3.pending_uploads("bkt"), 0);
    // Only the two missing parts were uploaded after the resume.
    assert_eq!(server.s3.calls("UploadPart"), 5);

    // A resume state whose upload is gone starts a fresh upload.
    let w = b.begin_write(&p, WriteOptions { resume: Some(state), ..opts(data.len()) }).await.unwrap();
    assert!(w.completed().is_empty());
    assert_eq!(server.s3.calls("CreateMultipartUpload"), 2);
    w.abort(false).await.unwrap();
    assert_eq!(server.s3.pending_uploads("bkt"), 0, "abort(false) must remove the upload");
}

#[tokio::test]
async fn resume_ignores_parts_that_do_not_fit_the_layout() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    let data = payload(PS * 2 + 10, 8);
    let p = vp("x.bin");
    let w = b.begin_write(&p, opts(data.len())).await.unwrap();
    w.write_at(0, data.slice(..PS)).await.unwrap();
    // A short part where a full one belongs (e.g. a truncated attempt).
    w.write_at(PS as u64, data.slice(PS..PS + 5)).await.unwrap();
    let state = w.resume_state().unwrap();
    w.abort(true).await.unwrap();
    let w = b.begin_write(&p, WriteOptions { resume: Some(state), ..opts(data.len()) }).await.unwrap();
    assert_eq!(w.completed(), vec![0..MIN_PART]);
    w.write_at(PS as u64, data.slice(PS..2 * PS)).await.unwrap();
    w.write_at(2 * PS as u64, data.slice(2 * PS..)).await.unwrap();
    w.finish().await.unwrap();
    assert_eq!(read_all(&b, &p).await.unwrap(), data);
}

#[tokio::test]
async fn checksum_is_md5_only_for_single_part_objects() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    assert!(b.capabilities().checksums.contains(&ChecksumKind::Md5));

    let small = payload(5000, 1);
    put(&b, "small.bin", &small, opts(small.len())).await;
    let c = b.checksum(&vp("small.bin"), ChecksumKind::Md5).await.unwrap().expect("single-part object has an MD5");
    assert_eq!(c, Checksum { kind: ChecksumKind::Md5, hex: md5_hex(&small) });
    assert_eq!(b.stat(&vp("small.bin")).await.unwrap().checksum, Some(c));
    assert_eq!(b.checksum(&vp("small.bin"), ChecksumKind::Sha256).await.unwrap(), None);

    // SAFE-3: a multipart ETag is not an MD5 and must not be reported as one.
    let big = payload(PS * 2 + 77, 2);
    let e = put(&b, "big.bin", &big, opts(big.len())).await;
    let st = b.stat(&vp("big.bin")).await.unwrap();
    let etag = st.etag.clone().unwrap();
    assert!(etag.trim_matches('"').ends_with("-3"), "expected a multipart ETag, got {etag}");
    assert_ne!(etag.trim_matches('"'), md5_hex(&big));
    assert_eq!(b.checksum(&vp("big.bin"), ChecksumKind::Md5).await.unwrap(), None);
    assert_eq!(st.checksum, None);
    assert_eq!(e.checksum, None);

    // Every part and the single PUT carried a Content-MD5 the server verified.
    assert_eq!(server.s3.state().md5_checked, 4);

    // A profile that does not vouch for ETags never reports an MD5.
    let mut cfg = server.config(Some("bkt"));
    cfg.provider = ls_backend_s3::S3Provider::StorjGateway;
    let storj = S3Backend::connect(cfg).await.unwrap();
    assert!(storj.capabilities().checksums.is_empty());
    assert_eq!(storj.checksum(&vp("small.bin"), ChecksumKind::Md5).await.unwrap(), None);
    assert_eq!(storj.stat(&vp("small.bin")).await.unwrap().checksum, None);
}

#[tokio::test]
async fn mtime_metadata_round_trip_is_rclone_compatible() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    let ms = 1_600_000_000_123;
    let mut o = WriteOptions { mtime_ms: Some(ms), content_type: Some("text/plain".into()), ..opts(10) };
    o.metadata.insert("color".into(), "blue".into());
    let data = payload(10, 1);
    let e = put(&b, "m.txt", &data, o.clone()).await;
    assert_eq!(e.mtime_ms, Some(ms));
    // On the wire: rclone's key and decimal-seconds format.
    let stored = server.s3.object("bkt", "m.txt").unwrap();
    assert_eq!(stored.metadata.get("mtime").map(String::as_str), Some("1600000000.123"));
    assert_eq!(stored.metadata.get("color").map(String::as_str), Some("blue"));
    assert_eq!(stored.content_type.as_deref(), Some("text/plain"));
    let st = b.stat(&vp("m.txt")).await.unwrap();
    assert_eq!(st.mtime_ms, Some(ms));
    assert_eq!(st.content_type.as_deref(), Some("text/plain"));
    assert_eq!(st.metadata.get("color").map(String::as_str), Some("blue"));
    assert!(!st.metadata.contains_key("mtime"), "the mtime key is not user metadata");
    assert_eq!(st.etag, e.etag);

    // Multipart uploads carry it too.
    let big = payload(PS + 5, 3);
    o.size = Some(big.len() as u64);
    put(&b, "big.bin", &big, o).await;
    let stored = server.s3.object("bkt", "big.bin").unwrap();
    assert_eq!(stored.metadata.get("mtime").map(String::as_str), Some("1600000000.123"));
    assert_eq!(stored.metadata.get("color").map(String::as_str), Some("blue"));
    assert_eq!(stored.content_type.as_deref(), Some("text/plain"));
    assert_eq!(b.stat(&vp("big.bin")).await.unwrap().mtime_ms, Some(ms));

    // A value written by rclone (nanosecond precision) is understood.
    server.s3.seed("bkt", "rclone.txt", "x");
    server.s3.update("bkt", "rclone.txt", |o| {
        o.metadata.insert("mtime".into(), "1487691170.191239848".into());
    });
    assert_eq!(b.stat(&vp("rclone.txt")).await.unwrap().mtime_ms, Some(1_487_691_170_191));

    // Without the metadata, LastModified is reported.
    server.s3.seed("bkt", "plain.txt", "x");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let m = b.stat(&vp("plain.txt")).await.unwrap().mtime_ms.unwrap();
    assert!((m - now).abs() < 60_000, "{m} vs {now}");

    // A plain listing carries LastModified; with real times it agrees with stat.
    assert!(!b.lists_real_times());
    let listed = list_all(&b, &VPath::root(), false).await.unwrap();
    let l = listed.iter().find(|e| e.name() == "m.txt").unwrap();
    assert!((l.mtime_ms.unwrap() - now).abs() < 60_000);
    let listed: Vec<_> = b.list_with_times(&VPath::root(), false).try_concat().await.unwrap();
    let l = listed.iter().find(|e| e.name() == "m.txt").unwrap();
    assert_eq!(l.mtime_ms, Some(ms));
    assert_eq!(l.content_type.as_deref(), Some("text/plain"));

    // set_mtime rewrites the metadata in place and keeps the rest.
    b.set_mtime(&vp("m.txt"), 1_500_000_000_000).await.unwrap();
    let st = b.stat(&vp("m.txt")).await.unwrap();
    assert_eq!(st.mtime_ms, Some(1_500_000_000_000));
    assert_eq!(st.metadata.get("color").map(String::as_str), Some("blue"));
    assert_eq!(st.content_type.as_deref(), Some("text/plain"));
    assert_eq!(read_all(&b, &vp("m.txt")).await.unwrap(), data);
}

#[tokio::test]
async fn marker_and_implied_folders_look_identical() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    server.s3.seed("bkt", "a/implied/deep/x.txt", "x");
    b.mkdir(&vp("a/marked")).await.unwrap();
    b.mkdir(&vp("a/marked")).await.unwrap();
    assert_eq!(server.s3.calls("PutObject"), 1, "mkdir of an existing folder writes nothing");
    let marker = server.s3.object("bkt", "a/marked/").expect("mkdir writes a `name/` marker");
    assert!(marker.data.is_empty());

    let strip = |e: &Entry| {
        let mut e = e.clone();
        e.path = VPath::root();
        e
    };
    let mut top = list_all(&b, &vp("a"), false).await.unwrap();
    top.sort_by(|x, y| x.path.cmp(&y.path));
    assert_eq!(top.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["a/implied", "a/marked"]);
    assert!(top.iter().all(Entry::is_dir));
    assert_eq!(strip(&top[0]), strip(&top[1]));
    let (si, sm) = (b.stat(&vp("a/implied")).await.unwrap(), b.stat(&vp("a/marked")).await.unwrap());
    assert!(si.is_dir() && sm.is_dir());
    assert_eq!(strip(&si), strip(&sm));
    assert_eq!(strip(&si), strip(&top[0]));

    // Recursive: every intermediate folder exactly once, no entry named "".
    let mut rec: Vec<(String, bool)> =
        list_all(&b, &VPath::root(), true).await.unwrap().iter().map(|e| (e.path.to_string(), e.is_dir())).collect();
    rec.sort();
    let want = [
        ("a", true),
        ("a/implied", true),
        ("a/implied/deep", true),
        ("a/implied/deep/x.txt", false),
        ("a/marked", true),
    ];
    assert_eq!(rec, want.iter().map(|(p, d)| (p.to_string(), *d)).collect::<Vec<_>>());

    // A folder holding only its marker lists as empty; a missing one is NotFound.
    assert!(list_all(&b, &vp("a/marked"), false).await.unwrap().is_empty());
    assert!(list_all(&b, &vp("a/marked"), true).await.unwrap().is_empty());
    assert_eq!(list_all(&b, &vp("a/nope"), false).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(b.stat(&vp("a/nope")).await.unwrap_err().kind, ErrorKind::NotFound);
    // "a/impl" is a key prefix but not a folder.
    assert_eq!(b.stat(&vp("a/impl")).await.unwrap_err().kind, ErrorKind::NotFound);
    // The empty bucket root exists.
    let empty = TestServer::start(&["empty"]).await;
    assert!(list_all(&empty.backend(Some("empty")).await, &VPath::root(), true).await.unwrap().is_empty());

    // mkdir refuses when a file has the name.
    assert_eq!(b.mkdir(&vp("a/implied/deep/x.txt")).await.unwrap_err().kind, ErrorKind::AlreadyExists);

    // Deleting a folder removes its marker; an implied folder has none.
    let r = b.delete(&[DeleteItem::dir(vp("a/marked")), DeleteItem::dir(vp("a/implied"))]).await;
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    assert_eq!(server.s3.keys("bkt"), vec!["a/implied/deep/x.txt"]);
    assert!(b.stat(&vp("a/implied")).await.unwrap().is_dir());
    assert_eq!(b.stat(&vp("a/marked")).await.unwrap_err().kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn listing_pages_and_batched_delete_of_2500_keys() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    assert_eq!(b.capabilities().delete_batch, 1000);
    for i in 0..2500 {
        server.s3.seed("bkt", &format!("many/d{:02}/f{i:04}", i % 50), "x");
    }
    server.s3.seed("bkt", "keep", "x");

    // One batch per ListObjectsV2 page.
    let mut s = b.list(&vp("many"), true);
    let (mut batches, mut files, mut dirs) = (0, Vec::new(), 0);
    while let Some(batch) = s.next().await {
        batches += 1;
        for e in batch.unwrap() {
            if e.is_dir() { dirs += 1 } else { files.push(e.path) }
        }
    }
    assert_eq!((batches, files.len(), dirs), (3, 2500, 50));
    assert_eq!(server.s3.calls("ListObjectsV2"), 3);
    // Delimited listings page too (50 common prefixes, 20 per page).
    server.s3.state().page_size = 20;
    let top = list_all(&b, &vp("many"), false).await.unwrap();
    assert_eq!(top.len(), 50);
    assert!(top.iter().all(Entry::is_dir));

    let mut items: Vec<DeleteItem> = files.into_iter().map(DeleteItem::file).collect();
    items.insert(1234, DeleteItem::file(vp("many/never-existed")));
    let res = b.delete(&items).await;
    assert_eq!(res.len(), 2501);
    assert!(res.iter().all(Result::is_ok));
    assert_eq!(server.s3.state().delete_batches, vec![1000, 1000, 501]);
    assert_eq!(server.s3.state().delete_md5, 3, "DeleteObjects must carry Content-MD5");
    assert_eq!(server.s3.keys("bkt"), vec!["keep"]);

    // A single item uses DeleteObject.
    let res = b.delete(&[DeleteItem::file(vp("keep"))]).await;
    assert!(res[0].is_ok());
    assert_eq!(server.s3.calls("DeleteObject"), 1);
    assert_eq!(server.s3.calls("DeleteObjects"), 3);
}

#[tokio::test]
async fn delete_reports_per_item_results_in_order() {
    let server = TestServer::start(&["bkt"]).await;
    server.s3.state().buckets.get_mut("bkt").unwrap().object_lock = true;
    let b = server.backend(Some("bkt")).await;
    for k in ["a", "locked", "c"] {
        server.s3.seed("bkt", k, "x");
    }
    assert!(!b.delete_blocked(&vp("locked")).await.unwrap());
    server.s3.state().retained.insert(("bkt".into(), "locked".into()));
    assert!(b.delete_blocked(&vp("locked")).await.unwrap(), "retention must be detected (REN-8)");
    assert!(!b.delete_blocked(&vp("a")).await.unwrap());

    let items = [
        DeleteItem::file(vp("a")),
        DeleteItem::file(vp("locked")),
        DeleteItem::file(vp("c")),
        DeleteItem::dir(VPath::root()),
    ];
    let res = b.delete(&items).await;
    assert!(res[0].is_ok() && res[2].is_ok());
    assert_eq!(res[1].as_ref().unwrap_err().kind, ErrorKind::Locked);
    assert_eq!(res[3].as_ref().unwrap_err().kind, ErrorKind::InvalidPath);
    assert_eq!(server.s3.keys("bkt"), vec!["locked"]);
    // Same through the single-object path.
    let res = b.delete(&[DeleteItem::file(vp("locked"))]).await;
    assert_eq!(res[0].as_ref().unwrap_err().kind, ErrorKind::Locked);

    // Legal hold.
    server.s3.state().retained.clear();
    assert!(!b.delete_blocked(&vp("locked")).await.unwrap());
    server.s3.state().legal_hold.insert(("bkt".into(), "locked".into()));
    assert!(b.delete_blocked(&vp("locked")).await.unwrap());

    // A bucket without Object Lock answers with an error, which means "no".
    let plain = TestServer::start(&["plain"]).await;
    plain.s3.seed("plain", "f", "x");
    let pb = plain.backend(Some("plain")).await;
    assert!(!pb.delete_blocked(&vp("f")).await.unwrap());
    assert_eq!(plain.s3.calls("GetObjectLegalHold"), 1);
    assert_eq!(plain.s3.calls("GetObjectRetention"), 1);
}

#[tokio::test]
async fn server_copy_method_follows_the_profile() {
    let server = TestServer::start(&["bkt", "other"]).await;
    let limit = 100_000u64;
    server.s3.state().max_copy = limit;
    let b = server.backend(Some("bkt")).await.with_copy_limits(Some(limit), true, MIN_PART);
    assert_eq!(b.capabilities().server_copy, Some(CopyLimits { max_single: Some(limit), multipart_copy: true }));

    let big = payload(300_000, 5);
    let mut o =
        WriteOptions { mtime_ms: Some(1_600_000_000_000), content_type: Some("video/mp4".into()), ..opts(big.len()) };
    o.metadata.insert("owner".into(), "ann".into());
    put(&b, "src/big.bin", &big, o.clone()).await;
    let src = b.stat(&vp("src/big.bin")).await.unwrap();
    server.s3.update("bkt", "src/big.bin", |o| {
        o.tags = vec![("project".into(), "x1".into()), ("tier".into(), "gold".into())]
    });

    // Above the single-copy limit: UploadPartCopy (BE-6).
    let e = b.server_copy(&vp("src/big.bin"), &vp("dst/big copy.bin"), &VersionPin::from_entry(&src)).await.unwrap();
    assert_eq!(server.s3.calls("CopyObject"), 0);
    assert_eq!(server.s3.calls("UploadPartCopy"), 300_000usize.div_ceil(PS));
    assert_eq!(e.size, big.len() as u64);
    assert_eq!(e.path, vp("dst/big copy.bin"));
    assert_eq!(e.mtime_ms, Some(1_600_000_000_000));
    assert_eq!(e.content_type.as_deref(), Some("video/mp4"));
    assert_eq!(e.metadata.get("owner").map(String::as_str), Some("ann"));
    let stored = server.s3.object("bkt", "dst/big copy.bin").unwrap();
    assert_eq!(stored.data, big);
    assert_eq!(stored.tags, vec![("project".to_string(), "x1".to_string()), ("tier".to_string(), "gold".to_string())]);
    assert_eq!(server.s3.pending_uploads("bkt"), 0);

    // At or below the limit: one CopyObject, which keeps metadata and tags.
    let small = payload(limit as usize, 6);
    o.size = Some(small.len() as u64);
    put(&b, "src/small ü+.bin", &small, o).await;
    let src_small = b.stat(&vp("src/small ü+.bin")).await.unwrap();
    server.s3.update("bkt", "src/small ü+.bin", |o| o.tags = vec![("k".into(), "v".into())]);
    server.s3.reset_calls();
    let e = b
        .server_copy(&vp("src/small ü+.bin"), &vp("dst/small.bin"), &VersionPin::from_entry(&src_small))
        .await
        .unwrap();
    assert_eq!((server.s3.calls("CopyObject"), server.s3.calls("UploadPartCopy")), (1, 0));
    assert_eq!(e.mtime_ms, Some(1_600_000_000_000));
    let stored = server.s3.object("bkt", "dst/small.bin").unwrap();
    assert_eq!(stored.data, small);
    assert_eq!(stored.content_type.as_deref(), Some("video/mp4"));
    assert_eq!(stored.metadata.get("owner").map(String::as_str), Some("ann"));
    assert_eq!(stored.tags, vec![("k".to_string(), "v".to_string())]);

    // An object without stored mtime keeps its LastModified through the copy (REN-7).
    server.s3.seed("bkt", "src/plain.txt", "hello");
    server.s3.update("bkt", "src/plain.txt", |o| {
        o.modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_400_000_000);
        o.content_type = Some("text/x-test".into());
        o.metadata.insert("a".into(), "b".into());
        o.tags = vec![("t".into(), "1".into())];
    });
    let e = b.server_copy(&vp("src/plain.txt"), &vp("dst/plain.txt"), &VersionPin::none()).await.unwrap();
    assert_eq!(e.mtime_ms, Some(1_400_000_000_000));
    let stored = server.s3.object("bkt", "dst/plain.txt").unwrap();
    assert_eq!(stored.content_type.as_deref(), Some("text/x-test"));
    assert_eq!(stored.metadata.get("a").map(String::as_str), Some("b"));
    assert_eq!(stored.tags, vec![("t".to_string(), "1".to_string())]);

    // A stale pin is refused, for both methods, and nothing is written.
    let stale = VersionPin { etag: Some("\"00000000000000000000000000000000\"".into()), ..Default::default() };
    for from in ["src/small ü+.bin", "src/big.bin"] {
        let err = b.server_copy(&vp(from), &vp("dst/stale.bin"), &stale).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Changed, "{err}");
    }
    assert!(server.s3.object("bkt", "dst/stale.bin").is_none());
    let err = b.server_copy(&vp("src/nope"), &vp("dst/x"), &VersionPin::none()).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);

    // A profile without UploadPartCopy (Storj gateway) declines large copies,
    // so the engine falls back to a transfer.
    let storj_like = b.clone().with_copy_limits(Some(limit), false, MIN_PART);
    assert_eq!(
        storj_like.capabilities().server_copy,
        Some(CopyLimits { max_single: Some(limit), multipart_copy: false })
    );
    let err = storj_like.server_copy(&vp("src/big.bin"), &vp("dst/no.bin"), &VersionPin::none()).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
    // ... and with a high limit it uses CopyObject for the same object.
    server.s3.state().max_copy = u64::MAX;
    server.s3.reset_calls();
    let high = b.clone().with_copy_limits(Some(671_000_000_000), false, MIN_PART);
    high.server_copy(&vp("src/big.bin"), &vp("dst/one-call.bin"), &VersionPin::none()).await.unwrap();
    assert_eq!((server.s3.calls("CopyObject"), server.s3.calls("UploadPartCopy")), (1, 0));
    assert_eq!(server.s3.object("bkt", "dst/one-call.bin").unwrap().data, big);

    // Same account, other bucket: copy between buckets without a fixed bucket.
    let acct = server.backend(None).await;
    assert_eq!(acct.endpoint_id(), b.endpoint_id());
    acct.server_copy(&vp("bkt/src/plain.txt"), &vp("other/p.txt"), &VersionPin::none()).await.unwrap();
    assert_eq!(server.s3.object("other", "p.txt").unwrap().data, Bytes::from("hello"));
}

#[tokio::test]
async fn share_link_is_a_plain_http_get() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    assert!(b.capabilities().share_links);
    let data = payload(4321, 9);
    put(&b, "shared/report ü.bin", &data, opts(data.len())).await;
    let url = b.share_link(&vp("shared/report ü.bin"), 600).await.unwrap().url;
    assert!(url.starts_with(&format!("{}/bkt/shared/", server.endpoint())), "{url}");
    assert!(url.contains("X-Amz-Expires=600") && url.contains("X-Amz-Signature="), "{url}");
    assert!(!url.contains(SECRET_KEY));

    let (status, body) = http_get(&server, &url).await;
    assert_eq!(status, 200);
    assert_eq!(body, data);
    // A tampered URL is rejected by the server, so the 200 above was earned.
    let bad = url.replace("X-Amz-Expires=600", "X-Amz-Expires=601");
    assert_eq!(http_get(&server, &bad).await.0, 403);

    let err = b.share_link(&vp("shared/report ü.bin"), 8 * 24 * 3600).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
    assert_eq!(b.share_link(&VPath::root(), 60).await.unwrap_err().kind, ErrorKind::InvalidPath);
}

/// Unauthenticated HTTP/1.1 GET with no client library and no credentials.
async fn http_get(server: &TestServer, url: &str) -> (u16, Vec<u8>) {
    let path = url.strip_prefix(&server.endpoint()).unwrap();
    let mut s = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", server.addr);
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    if status == 200 {
        assert!(!head.to_ascii_lowercase().contains("transfer-encoding: chunked"), "test client expects a sized body");
    }
    (status, raw[split + 4..].to_vec())
}

#[tokio::test]
async fn abandoned_uploads_are_listed_and_aborted() {
    let server = TestServer::start(&["bkt", "other"]).await;
    let b = server.backend(Some("bkt")).await;
    let data = payload(PS * 2, 4);
    let w = b.begin_write(&vp("up/a.bin"), opts(data.len())).await.unwrap();
    w.write_at(0, data.slice(..PS)).await.unwrap();
    w.abort(true).await.unwrap();
    let w2 = b.begin_write(&vp("b.bin"), opts(data.len())).await.unwrap();
    w2.abort(true).await.unwrap();

    let mut ups = b.list_abandoned_uploads().await.unwrap();
    ups.sort_by(|x, y| x.path.cmp(&y.path));
    assert_eq!(ups.iter().map(|u| u.path.as_str()).collect::<Vec<_>>(), vec!["b.bin", "up/a.bin"]);
    assert!(ups.iter().all(|u| !u.upload_id.is_empty() && u.started_ms.is_some()));

    // Without a fixed bucket every bucket is searched and paths include it.
    let acct = server.backend(None).await;
    let all = acct.list_abandoned_uploads().await.unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().all(|u| u.path.as_str().starts_with("bkt/")));

    b.abort_abandoned_upload(&ups[0]).await.unwrap();
    assert_eq!(server.s3.pending_uploads("bkt"), 1);
    acct.abort_abandoned_upload(all.iter().find(|u| u.path.as_str() == "bkt/up/a.bin").unwrap()).await.unwrap();
    assert_eq!(server.s3.pending_uploads("bkt"), 0);
    // Aborting again is not an error.
    b.abort_abandoned_upload(&ups[0]).await.unwrap();
    assert!(b.list_abandoned_uploads().await.unwrap().is_empty());
}

#[tokio::test]
async fn overwrite_false_closes_the_race_with_a_conditional_write() {
    for conditional in [true, false] {
        let server = TestServer::start(&["bkt"]).await;
        server.s3.state().conditional_put = conditional;
        let b = server.backend(Some("bkt")).await.with_conditional_put(conditional);
        let no_clobber = |n: usize| WriteOptions { overwrite: false, ..opts(n) };
        for (name, len) in [("single.bin", 100usize), ("multi.bin", PS * 2 + 1)] {
            let data = payload(len, 1);
            let p = vp(name);
            // Absent at begin_write, created by someone else before finish.
            let w = b.begin_write(&p, no_clobber(len)).await.unwrap();
            let WriteLayout::Parts { part_size } = w.layout() else { panic!("parts layout expected") };
            let mut off = 0;
            while off < len {
                let end = (off + part_size as usize).min(len);
                w.write_at(off as u64, data.slice(off..end)).await.unwrap();
                off = end;
            }
            server.s3.seed("bkt", name, "theirs");
            let heads = server.s3.calls("HeadObject");
            let err = w.finish().await.unwrap_err();
            assert_eq!(err.kind, ErrorKind::AlreadyExists, "conditional={conditional} {name}: {err}");
            assert_eq!(server.s3.object("bkt", name).unwrap().data, Bytes::from("theirs"));
            // With conditional writes the server decides; otherwise a late HEAD does.
            assert_eq!(server.s3.calls("HeadObject") - heads, usize::from(!conditional));
            // And the plain case: it exists when the write begins.
            let again = b.begin_write(&p, no_clobber(len)).await;
            assert_eq!(again.err().map(|e| e.kind), Some(ErrorKind::AlreadyExists));
        }
        // overwrite=false onto a free name works.
        let data = payload(PS + 1, 2);
        write_all(&b, &vp("free.bin"), data.clone(), no_clobber(data.len())).await.unwrap();
        assert_eq!(server.s3.object("bkt", "free.bin").unwrap().data, data);
    }
}

#[tokio::test]
async fn empty_and_unsized_objects() {
    let server = TestServer::start(&["bkt"]).await;
    let b = server.backend(Some("bkt")).await;
    // Zero bytes with no write_at at all.
    let w = b.begin_write(&vp("empty-none"), opts(0)).await.unwrap();
    assert_eq!(w.finish().await.unwrap().size, 0);
    // Zero bytes with one empty write_at.
    let w = b.begin_write(&vp("empty-one"), opts(0)).await.unwrap();
    w.write_at(0, Bytes::new()).await.unwrap();
    assert_eq!(w.finish().await.unwrap().size, 0);
    // Unknown size: multipart, here ending up empty, then with data.
    let unsized_ = WriteOptions { overwrite: true, ..Default::default() };
    let w = b.begin_write(&vp("empty-unsized"), unsized_.clone()).await.unwrap();
    w.write_at(0, Bytes::new()).await.unwrap();
    assert_eq!(w.finish().await.unwrap().size, 0);
    let w = b.begin_write(&vp("empty-unsized-none"), unsized_.clone()).await.unwrap();
    assert_eq!(w.finish().await.unwrap().size, 0);
    assert_eq!(server.s3.pending_uploads("bkt"), 0);
    for k in ["empty-none", "empty-one", "empty-unsized", "empty-unsized-none"] {
        assert!(server.s3.object("bkt", k).unwrap().data.is_empty(), "{k}");
        assert!(read_all(&b, &vp(k)).await.unwrap().is_empty());
    }
    let data = payload(PS + 10, 3);
    let w = b.begin_write(&vp("unsized.bin"), unsized_).await.unwrap();
    w.write_at(PS as u64, data.slice(PS..)).await.unwrap();
    w.write_at(0, data.slice(..PS)).await.unwrap();
    let e = w.finish().await.unwrap();
    assert_eq!(e.size, data.len() as u64);
    assert_eq!(server.s3.object("bkt", "unsized.bin").unwrap().data, data);

    // Misuse is refused rather than uploaded.
    let w = b.begin_write(&vp("bad.bin"), opts(PS * 3)).await.unwrap();
    assert!(w.write_at(5, data.slice(..10)).await.is_err(), "unaligned offset");
    w.write_at(0, data.slice(..PS)).await.unwrap();
    w.write_at(2 * PS as u64, data.slice(..PS)).await.unwrap();
    let err = w.finish().await.unwrap_err();
    assert!(err.message.contains("incomplete"), "{err}");
    assert!(server.s3.object("bkt", "bad.bin").is_none());

    // A requested part size is honoured within the limits.
    let o = WriteOptions { part_size: Some(MIN_PART * 2), ..opts(PS * 5) };
    let w = b.begin_write(&vp("ps.bin"), o).await.unwrap();
    assert_eq!(w.layout(), WriteLayout::Parts { part_size: MIN_PART * 2 });
    w.abort(false).await.unwrap();
    let o = WriteOptions { part_size: Some(1), ..opts(PS * 5) };
    let w = b.begin_write(&vp("ps.bin"), o).await.unwrap();
    assert_eq!(w.layout(), WriteLayout::Parts { part_size: MIN_PART });
    w.abort(false).await.unwrap();
    assert_eq!(server.s3.pending_uploads("bkt"), 1, "only the misused bad.bin upload remains");
}

#[tokio::test]
async fn account_root_lists_buckets() {
    let server = TestServer::start(&["alpha", "beta"]).await;
    server.s3.seed("alpha", "d/f.txt", "x");
    let b = server.backend(None).await;
    assert!(b.stat(&VPath::root()).await.unwrap().is_dir());
    let root = list_all(&b, &VPath::root(), false).await.unwrap();
    assert_eq!(
        root.iter().map(|e| (e.path.as_str(), e.is_dir())).collect::<Vec<_>>(),
        vec![("alpha", true), ("beta", true)]
    );
    let mut all: Vec<String> =
        list_all(&b, &VPath::root(), true).await.unwrap().iter().map(|e| e.path.to_string()).collect();
    all.sort();
    assert_eq!(all, vec!["alpha", "alpha/d", "alpha/d/f.txt", "beta"]);
    assert!(b.stat(&vp("alpha")).await.unwrap().is_dir());
    assert!(b.stat(&vp("alpha/d")).await.unwrap().is_dir());
    assert_eq!(b.stat(&vp("alpha/d/f.txt")).await.unwrap().path, vp("alpha/d/f.txt"));
    assert_eq!(b.stat(&vp("gamma")).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(b.stat(&vp("gamma/x")).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(list_all(&b, &vp("gamma"), false).await.unwrap_err().kind, ErrorKind::NotFound);
    assert!(list_all(&b, &vp("beta"), false).await.unwrap().is_empty());
    // A new folder at the root is a new bucket; an existing one is left alone.
    b.mkdir(&vp("gamma")).await.unwrap();
    b.mkdir(&vp("alpha")).await.unwrap();
    assert!(b.stat(&vp("gamma")).await.unwrap().is_dir());
    assert_eq!(server.s3.calls("CreateBucket"), 1);
    // Writing a file where a bucket name belongs is refused.
    assert_eq!(b.begin_write(&vp("alpha"), opts(1)).await.err().map(|e| e.kind), Some(ErrorKind::InvalidPath));
    // Deleting a bucket only works when it is empty.
    let r = b.delete(&[DeleteItem::dir(vp("gamma")), DeleteItem::dir(vp("alpha"))]).await;
    assert!(r[0].is_ok() && r[1].is_err());
    assert_eq!(server.s3.keys("alpha"), vec!["d/f.txt"]);
}

#[tokio::test]
async fn errors_are_classified_and_never_leak_the_secret() {
    let server = TestServer::start(&["bkt"]).await;
    // Wrong secret key.
    let mut cfg = server.config(Some("bkt"));
    cfg.secret_key = "wrong-secret-key-zzzzzzzzzzzzzzzzzzzz".into();
    let err = S3Backend::connect(cfg).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth, "{err}");
    assert!(!err.message.contains("wrong-secret-key"), "{err}");
    // Unknown access key.
    let mut cfg = server.config(Some("bkt"));
    cfg.access_key = "AKIAUNKNOWNUNKNOWN00".into();
    assert_eq!(S3Backend::connect(cfg).await.unwrap_err().kind, ErrorKind::Auth);
    // Missing bucket.
    let err = S3Backend::connect(server.config(Some("missing"))).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound, "{err}");
    // Nothing listening: transient, so the engine may retry.
    let mut cfg = server.config(Some("bkt"));
    cfg.endpoint = Some("http://127.0.0.1:1".into());
    let err = S3Backend::connect(cfg).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Transient, "{err}");
    assert!(!err.message.contains(SECRET_KEY));

    let b = server.backend(Some("bkt")).await;
    assert_eq!(b.endpoint_id(), format!("s3:{}:{ACCESS_KEY}", server.addr));
    assert!(!format!("{b:?}").contains(SECRET_KEY));
    assert!(!b.capabilities().versioning);
    let err = b.read_range(&vp("nope"), 0..10, &VersionPin::none()).await.err().unwrap();
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert!(!err.message.contains(SECRET_KEY));

    // Versioning is detected at connect.
    server.s3.state().buckets.get_mut("bkt").unwrap().versioning = true;
    assert!(server.backend(Some("bkt")).await.capabilities().versioning);
}
