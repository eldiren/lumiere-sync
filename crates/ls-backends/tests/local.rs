use ls_backends::LocalBackend;
use ls_testkit::{conformance, payload, vp};
use ls_vfs::*;

#[tokio::test]
async fn local_conformance() {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalBackend::rooted(dir.path());
    conformance::run_all(&b, &VPath::root()).await.unwrap();
}

#[tokio::test]
async fn whole_machine_paths_work() {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalBackend::whole_machine();
    let base = LocalBackend::vpath_for(dir.path()).unwrap();
    conformance::run_all(&b, &base).await.unwrap();
    // The root is browsable: drives on Windows, / elsewhere.
    let top = list_all(&b, &VPath::root(), false).await.unwrap();
    assert!(!top.is_empty());
}

#[tokio::test]
async fn long_paths_over_260_chars() {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalBackend::rooted(dir.path());
    let deep = (0..12).map(|i| format!("a-rather-long-folder-name-number-{i:02}")).collect::<Vec<_>>().join("/");
    let p = vp(&format!("{deep}/file.bin"));
    assert!(p.as_str().len() > 300);
    write_all(&b, &p, payload(5000, 1), WriteOptions { overwrite: true, ..Default::default() }).await.unwrap();
    assert_eq!(read_all(&b, &p).await.unwrap(), payload(5000, 1));
    let all = list_all(&b, &VPath::root(), true).await.unwrap();
    assert!(all.iter().any(|e| e.path == p));
}

#[tokio::test]
async fn temp_file_is_reused_on_resume_and_removed_on_abort() {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalBackend::rooted(dir.path());
    let data = payload(200_000, 2);
    let w = b
        .begin_write(&vp("f.bin"), WriteOptions { size: Some(200_000), overwrite: true, ..Default::default() })
        .await
        .unwrap();
    w.write_at(100_000, data.slice(100_000..)).await.unwrap();
    w.sync().await.unwrap();
    let st = w.resume_state().unwrap();
    w.abort(true).await.unwrap();
    let parts: Vec<_> =
        std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(parts.len(), 1);
    assert!(parts[0].ends_with(".lspart"), "{parts:?}");

    let w = b
        .begin_write(
            &vp("f.bin"),
            WriteOptions { size: Some(200_000), overwrite: true, resume: Some(st), ..Default::default() },
        )
        .await
        .unwrap();
    w.write_at(0, data.slice(..100_000)).await.unwrap();
    w.finish().await.unwrap();
    assert_eq!(std::fs::read(dir.path().join("f.bin")).unwrap(), data);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "temp file must be gone");

    // A resume token must not be able to point outside the folder.
    let evil = serde_json::json!({ "temp": "../escape.lspart" });
    let w = b
        .begin_write(
            &vp("g.bin"),
            WriteOptions { size: Some(10), overwrite: true, resume: Some(evil), ..Default::default() },
        )
        .await
        .unwrap();
    w.abort(false).await.unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn checksums_and_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalBackend::rooted(dir.path());
    write_all(
        &b,
        &vp("abc"),
        bytes::Bytes::from_static(b"abc"),
        WriteOptions { overwrite: true, ..Default::default() },
    )
    .await
    .unwrap();
    let c = b.checksum(&vp("abc"), ChecksumKind::Sha256).await.unwrap().unwrap();
    assert_eq!(c.hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert!(b.free_space(&vp("not/yet/there")).await.unwrap().unwrap() > 0);
}

#[tokio::test]
async fn rejects_escaping_components() {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalBackend::rooted(dir.path());
    assert!(VPath::parse("../x").is_err());
    if cfg!(windows) {
        // A component that smuggles a separator or drive must not resolve.
        let p = VPath::parse("a").unwrap().join("b").unwrap();
        assert!(b.os_path(&p).is_ok());
        assert!(b.os_path(&VPath::parse("C:evil").unwrap()).is_err());
        assert!(b.os_path(&VPath::parse("a\\..\\..\\evil").unwrap()).is_err());
    }
}
