//! Fuzz-style tests for paths and names that come from servers (spec §12.2, SEC-4).
//!
//! libFuzzer is not available on every platform this project builds on, so
//! these are property tests: structured generators that know what a hostile
//! name looks like, plus raw strings. Default run: a few hundred cases.
//! Long run: `cargo test -p ls-vfs --test fuzz_paths -- --ignored`

use ls_vfs::{NameRules, VPath, check_untrusted_name};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

/// Pieces a hostile server would put into a name.
fn nasty_piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("..".to_string()),
        Just(".".to_string()),
        Just("/".to_string()),
        Just("\\".to_string()),
        Just("\0".to_string()),
        Just(":".to_string()),
        Just("C:".to_string()),
        Just("\\\\server\\share".to_string()),
        Just("//server/share".to_string()),
        Just("\\\\?\\C:\\".to_string()),
        Just("CON".to_string()),
        Just("nul".to_string()),
        Just("COM1".to_string()),
        Just("LPT9.txt".to_string()),
        Just("aux.tar.gz".to_string()),
        Just(" ".to_string()),
        Just("...".to_string()),
        Just("file.txt:stream".to_string()),
        Just("::$DATA".to_string()),
        Just("\r\n".to_string()),
        Just("\u{202e}".to_string()),
        Just("%2e%2e%2f".to_string()),
        Just("a".repeat(300)),
        Just("é".repeat(200)),
        "[a-zA-Z0-9._ -]{0,12}",
        any::<char>().prop_map(|c| c.to_string()),
    ]
}

fn nasty() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => proptest::collection::vec(nasty_piece(), 0..8).prop_map(|v| v.concat()),
        1 => any::<String>(),
        1 => proptest::collection::vec(any::<u8>(), 0..64).prop_map(|b| String::from_utf8_lossy(&b).into_owned()),
    ]
}

/// What every `VPath` must look like, however it was made.
fn well_formed(p: &VPath) -> Result<(), TestCaseError> {
    let s = p.as_str();
    prop_assert!(!s.starts_with('/') && !s.ends_with('/'), "leading or trailing separator: {s:?}");
    prop_assert!(!s.contains('\0'), "NUL in {s:?}");
    if !s.is_empty() {
        for c in s.split('/') {
            prop_assert!(!c.is_empty(), "empty component in {s:?}");
            prop_assert!(c != "." && c != "..", "dot component in {s:?}");
        }
    }
    prop_assert_eq!(p.is_root(), s.is_empty());
    prop_assert_eq!(p.depth(), p.components().count());
    Ok(())
}

fn vpath_case(a: &str, b: &str) -> Result<(), TestCaseError> {
    let Ok(p) = VPath::parse(a) else {
        // Only `..` and NUL are refused.
        prop_assert!(a.split('/').any(|c| c == "..") || a.contains('\0'), "refused a harmless path {a:?}");
        return Ok(());
    };
    well_formed(&p)?;
    // Parsing is idempotent and the text forms do not panic.
    prop_assert_eq!(&VPath::parse(p.as_str()).unwrap(), &p);
    let _ = (format!("{p}"), format!("{p:?}"), p.extension(), p.as_prefix());
    // Walking up ends at the root after exactly `depth` steps.
    let mut cur = p.clone();
    for _ in 0..p.depth() {
        prop_assert!(p.starts_with(&cur));
        let up = cur.parent().unwrap();
        well_formed(&up)?;
        prop_assert_eq!(up.depth() + 1, cur.depth());
        prop_assert_eq!(up.join(cur.name()).unwrap(), cur.clone());
        cur = up;
    }
    prop_assert!(cur.is_root() && cur.parent().is_none());
    // Joining anything stays beneath the base, or fails.
    match p.join(b) {
        Ok(j) => {
            well_formed(&j)?;
            prop_assert!(j.starts_with(&p), "{j:?} escaped {p:?}");
            let rel = j.strip_prefix(&p).unwrap();
            prop_assert_eq!(&rel, &VPath::parse(b).unwrap());
            prop_assert_eq!(j.depth(), p.depth() + rel.depth());
            prop_assert_eq!(p.join_path(&rel), j);
        }
        Err(_) => prop_assert!(VPath::parse(b).is_err()),
    }
    if let Ok(w) = p.with_name(b) {
        well_formed(&w)?;
        if let Some(parent) = p.parent() {
            prop_assert!(w.starts_with(&parent), "with_name left the folder: {w:?}");
        }
    }
    // A sibling whose name merely starts the same is not "beneath".
    if !p.is_root() {
        let sibling = VPath::parse(&format!("{}x", p.as_str())).unwrap();
        prop_assert!(!sibling.starts_with(&p) && sibling.strip_prefix(&p).is_none());
    }
    // Stored paths (journal, job files, IPC) are read back through the same rules.
    let json = serde_json::to_string(&p).unwrap();
    prop_assert_eq!(serde_json::from_str::<VPath>(&json).unwrap(), p);
    match serde_json::from_str::<VPath>(&serde_json::to_string(a).unwrap()) {
        Ok(d) => well_formed(&d)?,
        Err(_) => prop_assert!(VPath::parse(a).is_err()),
    }
    Ok(())
}

fn untrusted_name_case(name: &str) -> Result<(), TestCaseError> {
    let base = VPath::parse("downloads/here").unwrap();
    match check_untrusted_name(name) {
        Ok(()) => {
            // An accepted name is exactly one component beneath the destination.
            let j = base.join(name).unwrap();
            prop_assert_eq!(j.depth(), 3);
            prop_assert_eq!(j.name(), name);
            prop_assert_eq!(j.parent().unwrap(), base);
        }
        Err(_) => {
            prop_assert!(
                name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0'),
                "refused a harmless name {name:?}"
            );
        }
    }
    Ok(())
}

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A name Windows will take as it is and that means only itself.
fn windows_safe(n: &str) -> Result<(), TestCaseError> {
    prop_assert!(!n.contains(['<', '>', ':', '"', '|', '?', '*', '\\', '/']), "illegal character left in {n:?}");
    prop_assert!(!n.chars().any(|c| (c as u32) < 0x20), "control character left in {n:?}");
    prop_assert!(!n.ends_with('.') && !n.ends_with(' '), "trailing dot or space left in {n:?}");
    let stem = n.split('.').next().unwrap_or("");
    prop_assert!(!RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)), "device name left in {n:?}");
    Ok(())
}

fn windows_case(name: &str) -> Result<(), TestCaseError> {
    let rules = NameRules::Windows;
    let enc = rules.encode(name);
    if check_untrusted_name(name).is_ok() {
        windows_safe(&enc)?;
        prop_assert!(rules.is_legal(&enc), "encode produced an illegal name {enc:?} from {name:?}");
        prop_assert_eq!(rules.encode(&enc), enc.clone(), "encoding twice changes the name");
        prop_assert_eq!(enc.chars().count() <= name.chars().count() + 1, true);
    }
    // A legal name needs no encoding, and is safe.
    if rules.is_legal(name) {
        windows_safe(name)?;
        prop_assert_eq!(&enc, name);
    }
    let _ = rules.decode(name);
    // The other rule sets only ever refuse what `check_untrusted_name` refuses.
    for r in [NameRules::Posix, NameRules::Object] {
        prop_assert_eq!(r.is_legal(name), check_untrusted_name(name).is_ok());
        prop_assert_eq!(r.encode(name), name);
        prop_assert_eq!(r.decode(name), name);
    }
    Ok(())
}

/// Names made only of characters that are not themselves substitutes: for
/// these the encoding is reversible, as the documentation promises.
fn plain_name() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        "[a-zA-Z0-9._ <>:\"|?*\\\\-]{1,6}",
        Just("CON".to_string()),
        Just("nul.txt".to_string()),
        Just("com7".to_string()),
        Just("LPT1.".to_string()),
        Just(". ".to_string()),
        Just("\t".to_string()),
        Just("\u{1f}".to_string()),
        Just("ü".to_string()),
    ];
    proptest::collection::vec(piece, 1..5).prop_map(|v| v.concat())
}

fn round_trip_case(name: &str) -> Result<(), TestCaseError> {
    if check_untrusted_name(name).is_err() {
        return Ok(());
    }
    let enc = NameRules::Windows.encode(name);
    windows_safe(&enc)?;
    prop_assert_eq!(NameRules::Windows.decode(&enc), name, "encoded as {:?}", enc);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn vpath_never_escapes(a in nasty(), b in nasty()) {
        vpath_case(&a, &b)?;
    }

    #[test]
    fn untrusted_names_are_one_component(name in nasty()) {
        untrusted_name_case(&name)?;
    }

    #[test]
    fn windows_encoding_always_yields_a_safe_name(name in nasty()) {
        windows_case(&name)?;
    }

    #[test]
    fn windows_encoding_is_reversible(name in plain_name()) {
        round_trip_case(&name)?;
    }
}

#[test]
fn known_hostile_names() {
    for bad in ["..", "a/../b", "../x", "x/..", "a/b\0c", "\0"] {
        assert!(VPath::parse(bad).is_err(), "{bad:?}");
    }
    for (input, want) in
        [("/etc/passwd", "etc/passwd"), ("//server/share", "server/share"), ("./a/./b/", "a/b"), ("", "")]
    {
        assert_eq!(VPath::parse(input).unwrap().as_str(), want);
    }
    for bad in ["", ".", "..", "a/b", "/", "x\0"] {
        assert!(check_untrusted_name(bad).is_err(), "{bad:?}");
    }
    for name in ["CON", "con", "NUL.txt", "com1.tar.gz", "LPT9", "a.", "a ", "a:b", "x\\y", "what?", "tab\there"] {
        assert!(!NameRules::Windows.is_legal(name), "{name:?} must not be legal on Windows");
        let e = NameRules::Windows.encode(name);
        assert!(NameRules::Windows.is_legal(&e), "{name:?} encodes to {e:?}, which is not legal");
        assert_eq!(NameRules::Windows.decode(&e), name);
    }
}

/// A stored path is data too: reading one back must not smuggle in what `parse` refuses.
#[test]
fn regression_deserialized_paths_are_validated() {
    for bad in ["\"../../etc/passwd\"", "\"a/../../b\"", "\"a\\u0000b\""] {
        assert!(serde_json::from_str::<VPath>(bad).is_err(), "accepted {bad}");
    }
    assert_eq!(serde_json::from_str::<VPath>("\"/a//b/\"").unwrap().as_str(), "a/b");
    assert_eq!(serde_json::to_string(&VPath::parse("a/b").unwrap()).unwrap(), "\"a/b\"");
    assert!(serde_json::from_str::<VPath>("5").is_err());
}

/// Long run: `cargo test -p ls-vfs --test fuzz_paths -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    let run = |f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() }))
    };
    run(&|r| r.run(&(nasty(), nasty()), |(a, b)| vpath_case(&a, &b)).unwrap());
    run(&|r| r.run(&nasty(), |n| untrusted_name_case(&n)).unwrap());
    run(&|r| r.run(&nasty(), |n| windows_case(&n)).unwrap());
    run(&|r| r.run(&plain_name(), |n| round_trip_case(&n)).unwrap());
}
