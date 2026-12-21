//! Property tests for the header and name parsers of the HTTP backend.
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-backends --lib fuzz -- --ignored`

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

type Check = std::result::Result<(), TestCaseError>;

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn nasty_piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("..".to_string()),
        Just("../".to_string()),
        Just("..\\".to_string()),
        Just("/".to_string()),
        Just("\\".to_string()),
        Just("\0".to_string()),
        Just(":".to_string()),
        Just("C:\\Windows\\".to_string()),
        Just("\\\\server\\share\\".to_string()),
        Just("/etc/passwd".to_string()),
        Just("CON".to_string()),
        Just("nul".to_string()),
        Just("COM1.txt".to_string()),
        Just("aux.".to_string()),
        Just(" ".to_string()),
        Just(".".to_string()),
        Just("...".to_string()),
        Just("file.txt:Zone.Identifier".to_string()),
        Just("::$DATA".to_string()),
        Just("\r\n".to_string()),
        Just("\u{7f}".to_string()),
        Just("\u{85}".to_string()),
        Just("\u{202e}".to_string()),
        Just("%2e%2e%2f".to_string()),
        Just("%00".to_string()),
        Just("%5c".to_string()),
        Just("a".repeat(400)),
        Just("é".repeat(300)),
        Just("😀".repeat(100)),
        "[a-zA-Z0-9._ -]{0,12}",
        any::<char>().prop_map(|c| c.to_string()),
    ]
}

pub(super) fn nasty() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => proptest::collection::vec(nasty_piece(), 0..8).prop_map(|v| v.concat()),
        1 => any::<String>(),
        1 => proptest::collection::vec(any::<u8>(), 0..64).prop_map(|b| String::from_utf8_lossy(&b).into_owned()),
    ]
}

/// SEC-4: the name is one harmless component on every system we write to.
pub(super) fn harmless(n: &str) -> Check {
    prop_assert!(!n.is_empty());
    prop_assert!(n != "." && n != "..", "dot name {n:?}");
    prop_assert!(
        !n.contains(['/', '\\', ':', '\0', '<', '>', '"', '|', '?', '*']),
        "path or stream syntax left in {n:?}"
    );
    prop_assert!(!n.chars().any(|c| c.is_control()), "control character left in {n:?}");
    prop_assert!(!n.ends_with('.') && !n.ends_with(' '), "trailing dot or space in {n:?}");
    prop_assert!(!n.starts_with(' '), "leading space in {n:?}");
    let stem = n.split('.').next().unwrap_or("");
    prop_assert!(!RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)), "device name {n:?}");
    prop_assert!(check_untrusted_name(n).is_ok());
    prop_assert!(NameRules::Windows.is_legal(n), "not a legal Windows name: {n:?}");
    // Room for the `.<id>.lspart` suffix within the 255 a file system allows.
    prop_assert!(n.len() <= 200, "name of {} bytes", n.len());
    prop_assert!(n.encode_utf16().count() <= 200, "name of {} UTF-16 units", n.encode_utf16().count());
    Ok(())
}

fn safe_name_case(raw: &str) -> Check {
    let n = safe_name(raw);
    harmless(&n)?;
    prop_assert_eq!(safe_name(&n), n.clone(), "cleaning a clean name changed it");
    // One component: joining it never leaves the folder.
    let dir = VPath::parse("Downloads").unwrap();
    let joined = dir.join(&n).unwrap();
    prop_assert_eq!(joined.parent().unwrap(), dir);
    prop_assert_eq!(joined.name(), n.as_str());
    Ok(())
}

fn disposition() -> impl Strategy<Value = String> {
    let value =
        prop_oneof![nasty(), nasty().prop_map(|n| format!("\"{n}\"")), nasty().prop_map(|n| format!("UTF-8''{n}"))];
    let part = prop_oneof![
        Just("attachment".to_string()),
        Just("inline".to_string()),
        value.clone().prop_map(|v| format!("filename={v}")),
        value.clone().prop_map(|v| format!("FileName={v}")),
        value.clone().prop_map(|v| format!("filename*={v}")),
        value.prop_map(|v| format!("FILENAME*={v}")),
        Just("filename=".to_string()),
        Just("filename*=".to_string()),
        Just("filename*=''".to_string()),
        Just("ﬁlename=x".to_string()),
        Just("İfilename=x".to_string()),
        nasty(),
    ];
    proptest::collection::vec(part, 0..5).prop_map(|v| v.join("; "))
}

fn disposition_case(header: &str) -> Check {
    if let Some(name) = name_from_disposition(header) {
        prop_assert!(!name.is_empty());
        // Whatever the server named, what reaches the disk is harmless.
        harmless(&safe_name(&name))?;
    }
    Ok(())
}

fn url_case(tail: &str) -> Check {
    for candidate in [format!("https://h.example/dir/{tail}"), tail.to_string()] {
        if let Ok(u) = Url::parse(&candidate) {
            harmless(&name_from_url(&u))?;
        }
        let red = redact_url(&candidate);
        // SEC-2: no credentials, query or fragment survive.
        if let Ok(u) = Url::parse(&red) {
            prop_assert!(u.username().is_empty() && u.password().is_none(), "credentials left in {red}");
            prop_assert!(u.fragment().is_none());
            prop_assert!(matches!(u.query(), None | Some("%E2%80%A6") | Some("…")), "query left in {red}");
        } else {
            prop_assert_eq!(red.as_str(), "<invalid url>");
        }
    }
    Ok(())
}

fn number() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0".to_string()),
        Just(u64::MAX.to_string()),
        Just("18446744073709551616".to_string()),
        Just("-1".to_string()),
        Just("*".to_string()),
        Just("".to_string()),
        Just(" 7 ".to_string()),
        any::<u64>().prop_map(|n| n.to_string()),
        "[0-9a-f+. -]{0,8}",
    ]
}

fn content_range() -> impl Strategy<Value = String> {
    prop_oneof![
        (number(), number(), number()).prop_map(|(s, e, t)| format!("bytes {s}-{e}/{t}")),
        (number(), number()).prop_map(|(s, e)| format!("bytes={s}-{e}")),
        Just("bytes */100".to_string()),
        Just("bytes".to_string()),
        Just("bytesé0-1/2".to_string()),
        any::<String>(),
    ]
}

fn header_number_case(v: &str) -> Check {
    if let Some((s, e, total)) = parse_content_range(v) {
        // Only what was really written is reported.
        prop_assert!(v.contains(&s.to_string()) && v.contains(&e.to_string()));
        if let Some(t) = total {
            prop_assert!(v.contains(&t.to_string()));
        }
    }
    let _ = parse_retry_after(v);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn safe_name_is_always_one_harmless_component(raw in nasty()) {
        safe_name_case(&raw)?;
    }

    #[test]
    fn content_disposition_never_panics_or_escapes(header in disposition()) {
        disposition_case(&header)?;
    }

    #[test]
    fn names_from_urls_are_harmless_and_redaction_is_complete(tail in nasty()) {
        url_case(&tail)?;
    }

    #[test]
    fn header_numbers_never_panic(v in content_range()) {
        header_number_case(&v)?;
    }

    #[test]
    fn retry_after_never_panics(v in prop_oneof![any::<String>(), number(), Just("Wed, 21 Oct 2015 07:28:00 GMT".to_string()), Just("Fri, 31 Dec 9999 23:59:59 GMT".to_string())]) {
        let _ = parse_retry_after(&v);
    }
}

#[test]
fn hostile_names_one_by_one() {
    for (raw, want) in [
        ("../../etc/passwd", "passwd"),
        ("..\\..\\Windows\\System32\\evil.dll", "evil.dll"),
        ("C:\\autoexec.bat", "autoexec.bat"),
        ("\\\\server\\share\\x.txt", "x.txt"),
        ("/", "download"),
        ("\0", "download"),
        ("...", "download"),
        (" . . ", "download"),
        ("a\0b.txt", "ab.txt"),
        ("line\r\nbreak.txt", "linebreak.txt"),
    ] {
        assert_eq!(safe_name(raw), want, "{raw:?}");
    }
    for raw in
        ["CON", "nul", "COM1", "LPT9.txt", "aux.tar.gz", "file.txt:stream", "x::$DATA", "name. ", "name .", "a?b*c"]
    {
        let n = safe_name(raw);
        harmless(&n).unwrap_or_else(|e| panic!("{raw:?} -> {n:?}: {e}"));
    }
}

/// Failing input found by `safe_name_is_always_one_harmless_component`: the
/// name is cleaned once when a download is requested and again when it is
/// scanned, and the two results differed.
#[test]
fn regression_cleaning_twice_changes_nothing() {
    for raw in [". .:", " . .a. . ", ". . .", "..a..", " .. x"] {
        let once = safe_name(raw);
        assert_eq!(safe_name(&once), once, "{raw:?}");
    }
    assert_eq!(safe_name(". .:"), "：");
}

/// Failing input found by `safe_name_is_always_one_harmless_component`: a
/// name longer than any file system accepts made the download fail when its
/// file was created.
#[test]
fn regression_very_long_names_are_shortened_and_keep_their_extension() {
    let long = format!("{}.tar.gz", "a".repeat(5000));
    let n = safe_name(&long);
    assert!(n.len() <= 200, "{} bytes", n.len());
    assert!(n.ends_with(".gz"), "{n}");
    // Cutting never splits a character, and never leaves a trailing dot or space.
    for raw in
        ["é".repeat(3000), "😀".repeat(900), format!("{} .txt", "a ".repeat(400)), format!("{}.", "x.".repeat(400))]
    {
        let n = safe_name(&raw);
        harmless(&n).unwrap_or_else(|e| panic!("{n:?}: {e}"));
    }
    // An absurd "extension" is not kept at the cost of the name.
    let n = safe_name(&format!("report.{}", "x".repeat(4000)));
    assert!(n.len() <= 200 && n.starts_with("report"), "{n}");
    // Names that fit are untouched.
    let fits = format!("{}.bin", "b".repeat(190));
    assert_eq!(safe_name(&fits), fits);
}

/// Long run: `cargo test -p ls-backends --lib fuzz -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    let run = |f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() }))
    };
    run(&|r| r.run(&nasty(), |s| safe_name_case(&s)).unwrap());
    run(&|r| r.run(&disposition(), |s| disposition_case(&s)).unwrap());
    run(&|r| r.run(&nasty(), |s| url_case(&s)).unwrap());
    run(&|r| r.run(&content_range(), |s| header_number_case(&s)).unwrap());
}
