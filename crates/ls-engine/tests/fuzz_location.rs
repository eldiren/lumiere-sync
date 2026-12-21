//! Fuzz-style tests for `remote:path` arguments and stored locations (CLI-1, spec §12.2).
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-engine --test fuzz_location -- --ignored`

use ls_engine::Location;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(":".to_string()),
        Just("/".to_string()),
        Just("\\".to_string()),
        Just("//".to_string()),
        Just("..".to_string()),
        Just(".".to_string()),
        Just("\0".to_string()),
        Just("C:".to_string()),
        Just("c".to_string()),
        Just("remote".to_string()),
        Just("\\\\?\\".to_string()),
        Just("\\\\.\\".to_string()),
        Just("\\\\server\\share".to_string()),
        Just("CON".to_string()),
        Just("~".to_string()),
        Just("%TEMP%".to_string()),
        Just("é".to_string()),
        Just(" ".to_string()),
        "[a-zA-Z0-9._-]{0,8}",
        any::<char>().prop_map(|c| c.to_string()),
    ]
}

fn argument() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => proptest::collection::vec(piece(), 0..8).prop_map(|v| v.concat()),
        1 => any::<String>(),
    ]
}

fn case(s: &str) -> Result<(), TestCaseError> {
    let Ok(loc) = Location::parse(s) else { return Ok(()) };
    // Whatever was typed, the path inside the place holds no way out of it.
    let p = loc.path.as_str();
    prop_assert!(!p.starts_with('/') && !p.ends_with('/') && !p.contains('\0'), "{p:?}");
    for c in loc.path.components() {
        prop_assert!(c != ".." && c != "." && !c.is_empty(), "{s:?} gave the path {p:?}");
    }
    if loc.is_local() {
        // A local path is always absolute: it never depends on where a job later runs.
        if cfg!(windows) && !loc.path.is_root() {
            let first = loc.path.components().next().unwrap_or("");
            let drive = first.len() == 2 && first.ends_with(':') && first.as_bytes()[0].is_ascii_alphabetic();
            // Anything else (a device such as CON, a network share) is refused when it is used.
            let refused = ls_backends::LocalBackend::whole_machine().os_path(&loc.path).is_err();
            prop_assert!(drive || refused, "{s:?} became the usable local path {p:?} without a drive");
        }
    } else {
        // A remote name is one word before the first colon, and never a drive letter.
        prop_assert!(!loc.remote.contains([':', '/', '\\']), "remote {:?}", loc.remote);
        prop_assert!(loc.remote.chars().count() > 1 || !loc.remote.chars().all(|c| c.is_ascii_alphabetic()));
        let prefix = format!("{}:", loc.remote);
        prop_assert!(s.starts_with(&prefix), "the remote name is not what was typed");
        // Written out and read again, it is the same place.
        let shown = loc.to_string();
        if !loc.path.as_str().starts_with("//") {
            let again = Location::parse(&shown).ok();
            prop_assert_eq!(again.as_ref(), Some(&loc), "{:?} shown as {:?}", s, shown);
        }
    }
    // Stored and read back (journal, job files, IPC).
    let json = serde_json::to_string(&loc).unwrap();
    prop_assert_eq!(serde_json::from_str::<Location>(&json).unwrap(), loc);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn locations_never_panic_or_climb(s in argument()) {
        case(&s)?;
    }
}

#[test]
fn locations_one_by_one() {
    for bad in ["remote:../x", "remote:a/../../b", "remote:a\\..\\b", "remote:a\0b"] {
        assert!(Location::parse(bad).is_err(), "{bad:?}");
    }
    let l = Location::parse("media:/films//2024/./x.mkv").unwrap();
    assert_eq!((l.remote.as_str(), l.path.as_str()), ("media", "films/2024/x.mkv"));
    let l = Location::parse("media:").unwrap();
    assert!(l.path.is_root());
    // One letter is a drive, not a remote.
    assert!(Location::parse("c:stuff").map(|l| l.is_local()).unwrap_or(true));
    // A stored location cannot carry `..` either.
    assert!(serde_json::from_str::<Location>(r#"{"remote":"media","path":"a/../../b"}"#).is_err());
    assert!(serde_json::from_str::<Location>(r#"{"remote":"","path":"../../etc/passwd"}"#).is_err());
}

/// Long run: `cargo test -p ls-engine --test fuzz_location -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases"]
fn long_run_50k() {
    let mut r = TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() });
    r.run(&argument(), |s| case(&s)).unwrap();
}
