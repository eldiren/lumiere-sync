//! Fuzz-style tests for the `Alt-Svc` header, which decides whether a
//! download is tried over HTTP/3 and on which UDP port (XFER-11, spec §12.2).
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-backends --features http3 --test fuzz_alt_svc -- --ignored`
#![cfg(feature = "http3")]

use ls_backends::h3::alt_svc_h3_port;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

const ORIGIN: &str = "files.example.org";

fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("h3".to_string()),
        Just("h3-29".to_string()),
        Just("h2".to_string()),
        Just("H3".to_string()),
        Just("=".to_string()),
        Just("\"".to_string()),
        Just("\\".to_string()),
        Just("\\\"".to_string()),
        Just(":".to_string()),
        Just(";".to_string()),
        Just(",".to_string()),
        Just(" ".to_string()),
        Just("ma=0".to_string()),
        Just("ma=\"0\"".to_string()),
        Just("ma=86400".to_string()),
        Just("persist=1".to_string()),
        Just("clear".to_string()),
        Just("443".to_string()),
        Just("0".to_string()),
        Just("65535".to_string()),
        Just("65536".to_string()),
        Just("-1".to_string()),
        Just("+443".to_string()),
        Just(ORIGIN.to_string()),
        Just("evil.example.net".to_string()),
        Just("[::1]".to_string()),
        Just("é".to_string()),
        "[a-z0-9.]{0,6}",
        any::<char>().prop_map(|c| c.to_string()),
    ]
}

fn header() -> impl Strategy<Value = String> {
    let entry = (
        prop_oneof![4 => Just("h3".to_string()), 1 => Just("h2".to_string()), 1 => Just("h3-29".to_string())],
        prop_oneof![
            Just(String::new()),
            Just(ORIGIN.to_string()),
            Just("FILES.example.ORG".to_string()),
            Just("evil.example.net".to_string())
        ],
        prop_oneof![
            Just("443".to_string()),
            Just("0".to_string()),
            Just("65536".to_string()),
            any::<u16>().prop_map(|p| p.to_string()),
            "[0-9+-]{0,6}"
        ],
        any::<bool>(),
        proptest::collection::vec(
            prop_oneof![Just("ma=0"), Just("ma=3600"), Just("MA=\"0\""), Just("persist=1"), Just("x")],
            0..3,
        ),
    )
        .prop_map(|(proto, host, port, quoted, params)| {
            let auth = if quoted { format!("\"{host}:{port}\"") } else { format!("{host}:{port}") };
            let mut s = format!("{proto}={auth}");
            for p in params {
                s.push_str("; ");
                s.push_str(p);
            }
            s
        });
    prop_oneof![
        3 => proptest::collection::vec(entry, 0..5).prop_map(|v| v.join(", ")),
        2 => proptest::collection::vec(piece(), 0..12).prop_map(|v| v.concat()),
        1 => any::<String>(),
    ]
}

fn case(values: &[String]) -> Result<(), TestCaseError> {
    let port = alt_svc_h3_port(values.iter().map(String::as_str), ORIGIN);
    if let Some(port) = port {
        prop_assert!(port != 0, "port 0 was offered");
        // The port was written in the header, for h3, and not for another host.
        let all = values.join(",");
        prop_assert!(all.contains(&port.to_string()) && all.contains("h3"), "port {port} came from nowhere: {all:?}");
        prop_assert!(!values.iter().any(|v| v.trim().eq_ignore_ascii_case("clear")), "`clear` was ignored");
        // Removing every mention of the origin's own name leaves only entries
        // without a host; an entry naming another host must never be the source.
        let only_foreign =
            values.iter().all(|v| !v.contains(":") || v.split(',').all(|e| e.contains("evil.example.net")));
        prop_assert!(!only_foreign, "an alternative on another host was accepted: {all:?}");
    }
    // The same answer whatever the case of the origin's name.
    prop_assert_eq!(alt_svc_h3_port(values.iter().map(String::as_str), &ORIGIN.to_uppercase()), port);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn alt_svc_never_panics_or_invents_a_port(values in proptest::collection::vec(header(), 0..4)) {
        case(&values)?;
    }

    #[test]
    fn raw_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..200), host in any::<String>()) {
        let text = String::from_utf8_lossy(&bytes);
        let _ = alt_svc_h3_port([text.as_ref()], &host);
        let _ = alt_svc_h3_port([text.as_ref(), "clear"], ORIGIN);
    }
}

#[test]
fn hostile_headers_one_by_one() {
    for (header, want) in [
        ("h3=\"evil.example.net:443\"", None),
        ("h3=\":0\"", None),
        ("h3=\":65536\"", None),
        ("h3=\":443\"; ma=0", None),
        ("h3=\":443", None),
        ("h3=\":44\\", None),
        ("h3=\"\\", None),
        ("h3=é:é", None),
        ("h2=\":443\"", None),
        ("clear", None),
        ("h3=\"files.example.org:8443\"", Some(8443)),
        ("h2=\":1\", h3=\":2\", h3=\":3\"", Some(2)),
    ] {
        assert_eq!(alt_svc_h3_port([header], ORIGIN), want, "{header}");
    }
    assert_eq!(alt_svc_h3_port(["h3=\":443\"", "clear"], ORIGIN), None);
}

/// Long run: `cargo test -p ls-backends --features http3 --test fuzz_alt_svc -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases"]
fn long_run_50k() {
    let mut r = TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() });
    r.run(&proptest::collection::vec(header(), 0..4), |v| case(&v)).unwrap();
}
