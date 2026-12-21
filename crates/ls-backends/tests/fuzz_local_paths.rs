//! Fuzz-style tests: a name supplied by a server never leaves the destination
//! folder on the local disk (spec §12.2, SEC-4).
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-backends --test fuzz_local_paths -- --ignored`

use ls_backends::LocalBackend;
use ls_backends::http::safe_name;
use ls_vfs::{Backend, VPath, WriteOptions};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::path::Component;

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn nasty_piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("..".to_string()),
        Just(".".to_string()),
        Just("/".to_string()),
        Just("\\".to_string()),
        Just("..\\".to_string()),
        Just("\0".to_string()),
        Just(":".to_string()),
        Just("C:".to_string()),
        Just("C:\\Windows".to_string()),
        Just("\\\\server\\share".to_string()),
        Just("\\\\?\\C:\\".to_string()),
        Just("\\\\.\\PhysicalDrive0".to_string()),
        Just("CON".to_string()),
        Just("nul".to_string()),
        Just("COM1".to_string()),
        Just("LPT9.txt".to_string()),
        Just("aux.tar.gz".to_string()),
        Just(" ".to_string()),
        Just("...".to_string()),
        Just("x.".to_string()),
        Just("x ".to_string()),
        Just("file.txt:stream".to_string()),
        Just("::$DATA".to_string()),
        Just("a".repeat(300)),
        "[a-zA-Z0-9._ -]{0,12}",
        any::<char>().prop_map(|c| c.to_string()),
    ]
}

fn nasty() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => proptest::collection::vec(nasty_piece(), 0..8).prop_map(|v| v.concat()),
        1 => any::<String>(),
    ]
}

/// The OS path of `p` is strictly inside `root`, one OS component per path component.
fn inside(b: &LocalBackend, p: &VPath) -> Result<bool, TestCaseError> {
    let root = b.os_path(&VPath::root()).unwrap();
    let Ok(os) = b.os_path_for_new(p) else { return Ok(false) };
    let rel = os.strip_prefix(&root);
    prop_assert!(rel.is_ok(), "{os:?} is not beneath {root:?}");
    let comps: Vec<Component<'_>> = rel.unwrap().components().collect();
    prop_assert_eq!(comps.len(), p.depth(), "{:?} became {:?}", p, os);
    for (c, want) in comps.iter().zip(p.components()) {
        let Component::Normal(name) = c else {
            return Err(TestCaseError::fail(format!("{p:?} produced the special component {c:?}")));
        };
        prop_assert_eq!(name.to_string_lossy(), want);
        prop_assert!(want != "." && want != ".." && !want.contains('\0'));
        if cfg!(windows) {
            // What Windows would reinterpret: other drives and streams, device names, trimmed endings.
            prop_assert!(!want.contains([':', '\\']), "Windows path syntax accepted in {want:?}");
            let stem = want.split('.').next().unwrap_or("");
            prop_assert!(!RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)), "device name accepted: {want:?}");
            prop_assert!(!want.ends_with('.') && !want.ends_with(' '), "trailing dot or space accepted: {want:?}");
        }
    }
    Ok(true)
}

fn os_path_case(b: &LocalBackend, raw: &str) -> Result<(), TestCaseError> {
    // As a whole path, as the backends build them from listings.
    if let Ok(p) = VPath::parse(raw) {
        inside(b, &p)?;
    }
    // As one name joined to a destination folder.
    let dest = VPath::parse("incoming").unwrap();
    if let Ok(p) = dest.join(raw) {
        inside(b, &p)?;
    }
    // After the cleaning that download names get, the path is always usable.
    let cleaned = dest.join(&safe_name(raw)).unwrap();
    prop_assert_eq!(cleaned.depth(), 2);
    prop_assert!(inside(b, &cleaned)?, "a cleaned name was refused: {:?}", cleaned);
    Ok(())
}

fn backend() -> (tempfile::TempDir, LocalBackend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let b = LocalBackend::rooted(root);
    (dir, b)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn os_paths_stay_inside_the_root(raw in nasty()) {
        let (_dir, b) = backend();
        os_path_case(&b, &raw)?;
    }
}

/// Really write files under hostile names: each lands inside the root or is refused.
#[tokio::test]
async fn hostile_names_written_for_real_stay_inside() {
    let (dir, b) = backend();
    let names = [
        "../outside.txt",
        "..\\outside.txt",
        "a/../../outside.txt",
        "C:\\outside.txt",
        "C:outside.txt",
        "\\\\?\\C:\\outside.txt",
        "/outside.txt",
        "\\outside.txt",
        "CON",
        "NUL",
        "nul.txt",
        "COM1",
        "LPT1.log",
        "trailing.",
        "trailing ",
        "stream.txt:hidden",
        "stream.txt::$DATA",
        "ok.txt",
        "sub/ok.txt",
        "with space/and.dots.txt",
    ];
    let mut written = 0;
    for raw in names {
        let Ok(p) = VPath::parse(raw) else { continue };
        match ls_vfs::write_all(&b, &p, bytes::Bytes::from_static(b"x"), WriteOptions::default()).await {
            Ok(e) => {
                written += 1;
                assert_eq!(e.size, 1, "{raw}");
                // It can be found again under exactly that name, as a regular file.
                let st = b.stat(&p).await.unwrap_or_else(|e| panic!("{raw} was written but cannot be found: {e}"));
                assert!(st.is_file() && st.size == 1, "{raw}");
            }
            Err(e) => assert_eq!(e.kind, ls_vfs::ErrorKind::InvalidPath, "{raw}: {e}"),
        }
    }
    assert!(written >= 3, "the harmless names must be writable");
    // Nothing appeared next to the root.
    let outside: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "root")
        .collect();
    assert!(outside.is_empty(), "files escaped the root: {outside:?}");
    // And every file inside it holds exactly what was written (no stream or device swallowed it).
    fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() { walk(&p, out) } else { out.push(p) }
        }
    }
    let mut files = Vec::new();
    walk(&dir.path().join("root"), &mut files);
    assert_eq!(files.len(), written, "{files:?}");
    for f in files {
        assert_eq!(std::fs::read(&f).unwrap(), b"x", "{f:?}");
    }
}

/// Failing inputs found by `os_paths_stay_inside_the_root` on Windows:
/// device names and names ending in a dot or a space were accepted, and `..`
/// was accepted on every system when it arrived in a path that had not been
/// through `VPath::parse` (a stored job).
#[test]
fn regression_reserved_and_dot_names_are_refused() {
    let (_dir, b) = backend();
    if cfg!(windows) {
        for bad in ["CON", "con", "NUL", "nul.txt", "COM1", "LPT9.tar.gz", "dir/AUX/file.txt", "name.", "name ", "a:b"]
        {
            let e = b.os_path_for_new(&VPath::parse(bad).unwrap()).expect_err(bad);
            assert_eq!(e.kind, ls_vfs::ErrorKind::InvalidPath, "{bad}");
        }
    }
    for fine in ["console", "nul_", "COM10", "a.b", "dir/file.txt", "‛CON", "name．"] {
        assert!(b.os_path_for_new(&VPath::parse(fine).unwrap()).is_ok(), "{fine}");
    }
    // A path read back from storage cannot carry `..` any more.
    assert!(serde_json::from_str::<VPath>("\"a/../../b\"").is_err());
}

/// Long run: `cargo test -p ls-backends --test fuzz_local_paths -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases"]
fn long_run_50k() {
    let (_dir, b) = backend();
    let mut r = TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() });
    r.run(&nasty(), |raw| os_path_case(&b, &raw)).unwrap();
}
