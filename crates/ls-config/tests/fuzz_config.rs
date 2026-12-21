//! Fuzz-style tests for the configuration files a person (or another program)
//! may have edited: settings.toml, remotes.toml and the encrypted secrets file
//! (spec §12.2). Whatever a file holds, reading it gives an error or values
//! inside the supported limits; it never panics.
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-config --test fuzz_config -- --ignored`

use ls_config::{
    ConfigError, EncryptedFileStore, Paths, Remote, RemoteKind, Remotes, SecretStore, Settings, parse_size,
    validate_remote_name,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

type Check = Result<(), TestCaseError>;

fn paths() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().to_path_buf());
    std::fs::create_dir_all(paths.settings_file().parent().unwrap()).unwrap();
    std::fs::create_dir_all(paths.secrets_file().parent().unwrap()).unwrap();
    (dir, paths)
}

fn value() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0".to_string()),
        Just("1".to_string()),
        Just("-1".to_string()),
        Just("33".to_string()),
        Just("255".to_string()),
        Just("256".to_string()),
        Just("65536".to_string()),
        Just("4294967296".to_string()),
        Just("9223372036854775807".to_string()),
        Just("-9223372036854775808".to_string()),
        Just("18446744073709551615".to_string()),
        Just("1e999".to_string()),
        Just("nan".to_string()),
        Just("inf".to_string()),
        Just("3.5".to_string()),
        Just("true".to_string()),
        Just("false".to_string()),
        Just("\"\"".to_string()),
        Just("\"dark\"".to_string()),
        Just("\"read-back\"".to_string()),
        Just("\"rename\"".to_string()),
        Just("\"..\\\\..\\\\x\"".to_string()),
        Just("[]".to_string()),
        Just("[0, 6, 7, 255]".to_string()),
        Just("[256]".to_string()),
        Just("[\"zip\", \"\", \".\", \"*\"]".to_string()),
        Just("{}".to_string()),
        Just("1979-05-27T07:32:00Z".to_string()),
        any::<i64>().prop_map(|n| n.to_string()),
        "[a-z0-9./ -]{0,12}".prop_map(|s| format!("{s:?}")),
        any::<String>().prop_map(|s| format!("{s:?}")),
    ]
}

fn settings_text() -> impl Strategy<Value = String> {
    let key = prop_oneof![
        Just("version"),
        Just("appearance"),
        Just("notifications"),
        Just("prevent_sleep"),
        Just("close_to_tray"),
        Just("confirm_emulated_over"),
        Just("show_hidden"),
        Just("max_connections_per_file"),
        Just("initial_connections"),
        Just("sftp_connections"),
        Just("segment_threshold_mib"),
        Just("parallel_large_files"),
        Just("parallel_small_files"),
        Just("verify"),
        Just("conflict"),
        Just("retries"),
        Just("memory_mib"),
        Just("limit_down_bps"),
        Just("limit_up_bps"),
        Just("schedule"),
        Just("direct_write"),
        Just("preserve_mtime"),
        Just("try_http3"),
        Just("dir"),
        Just("categories"),
        Just("clipboard_watch"),
        Just("capture_extensions"),
        Just("capture_min_size_kib"),
        Just("capture_excluded_sites"),
        Just("delete_guard_percent"),
        Just("delete_guard_count"),
        Just("time_tolerance_secs"),
        Just("ignore_one_hour_shift"),
        Just("check_for_updates"),
        Just("crash_reports"),
        Just("days"),
        Just("from_min"),
        Just("to_min"),
        Just("down_bps"),
        Just("up_bps"),
        Just("name"),
        Just("extensions"),
        Just("unknown"),
    ];
    let line = prop_oneof![
        8 => (key, value()).prop_map(|(k, v)| format!("{k} = {v}")),
        1 => Just("[ui]".to_string()),
        2 => Just("[transfers]".to_string()),
        1 => Just("[downloads]".to_string()),
        1 => Just("[sync]".to_string()),
        1 => Just("[privacy]".to_string()),
        1 => Just("[[transfers.schedule]]".to_string()),
        1 => Just("[[downloads.categories]]".to_string()),
        1 => Just("[unknown.table]".to_string()),
        1 => any::<String>().prop_map(|s| s.replace(['\n', '\r'], " ")),
    ];
    proptest::collection::vec(line, 0..20).prop_map(|v| v.join("\n"))
}

/// The limits `clamp` promises, and that the values can be used.
fn usable(s: &Settings) -> Check {
    let t = &s.transfers;
    prop_assert!((1..=32).contains(&t.max_connections_per_file));
    prop_assert!((1..=t.max_connections_per_file).contains(&t.initial_connections));
    prop_assert!((1..=16).contains(&t.sftp_connections));
    prop_assert!((1..=1 << 20).contains(&t.segment_threshold_mib));
    prop_assert!((1..=16).contains(&t.parallel_large_files));
    prop_assert!((1..=64).contains(&t.parallel_small_files));
    prop_assert!(t.retries <= 50);
    prop_assert!((64..=16384).contains(&t.memory_mib));
    prop_assert!(s.sync.delete_guard_percent <= 100);
    // The threshold is turned into bytes by its users.
    prop_assert!(t.segment_threshold_mib.checked_mul(1 << 20).is_some());
    prop_assert!(t.memory_mib.checked_mul(1 << 20).is_some());
    // Whatever the schedule holds, asking for the limits in force works at any time.
    for day in [0u8, 3, 6, 7, 255] {
        for minute in [0u16, 1, 719, 1439, 1440, u16::MAX] {
            let _ = s.limits_at(day, minute);
        }
    }
    for name in ["", "a.zip", ".", "x.", "movie.MKV", "noext", "a.b.c.tar.gz", "é.é"] {
        let _ = s.downloads.dir_for(name);
    }
    // And they can be written back and read again unchanged.
    let text = toml::to_string_pretty(s).map_err(|e| TestCaseError::fail(format!("cannot be saved: {e}")))?;
    let back: Settings =
        toml::from_str(&text).map_err(|e| TestCaseError::fail(format!("cannot be re-read: {e}\n{text}")))?;
    prop_assert_eq!(&back, s);
    Ok(())
}

fn load_case(bytes: &[u8]) -> Check {
    let (_dir, paths) = paths();
    load_case_in(&paths, bytes)
}

fn load_case_in(paths: &Paths, bytes: &[u8]) -> Check {
    std::fs::write(paths.settings_file(), bytes).unwrap();
    match Settings::load(paths) {
        Ok(s) => usable(&s)?,
        Err(e) => prop_assert!(!e.to_string().is_empty()),
    }
    // The file was only read.
    prop_assert_eq!(std::fs::read(paths.settings_file()).unwrap(), bytes);
    Ok(())
}

fn set_case(steps: &[(String, String)]) -> Check {
    let mut s = Settings::default();
    for (key, value) in steps {
        let before = s.clone();
        match s.set(key, value) {
            Ok(()) => usable(&s)?,
            // A refused change leaves everything as it was.
            Err(e) => {
                prop_assert!(!e.to_string().is_empty());
                prop_assert_eq!(&s, &before);
            }
        }
        let _ = s.get(key);
    }
    Ok(())
}

fn setting_key() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("appearance".to_string()),
        Just("ui.appearance".to_string()),
        Just("ui.notifications".to_string()),
        Just("ui.confirm_emulated_over".to_string()),
        Just("transfers.max_connections_per_file".to_string()),
        Just("transfers.initial_connections".to_string()),
        Just("transfers.segment_threshold_mib".to_string()),
        Just("transfers.memory_mib".to_string()),
        Just("transfers.retries".to_string()),
        Just("transfers.limit_down_bps".to_string()),
        Just("transfers.verify".to_string()),
        Just("transfers.conflict".to_string()),
        Just("transfers.schedule".to_string()),
        Just("transfers.direct_write".to_string()),
        Just("downloads.dir".to_string()),
        Just("downloads.categories".to_string()),
        Just("downloads.capture_min_size_kib".to_string()),
        Just("sync.delete_guard_percent".to_string()),
        Just("sync.time_tolerance_secs".to_string()),
        Just("version".to_string()),
        Just("".to_string()),
        Just(".".to_string()),
        Just("ui".to_string()),
        Just("ui.".to_string()),
        Just("ui..appearance".to_string()),
        Just("ui.appearance.x".to_string()),
        Just("transfers.schedule.0".to_string()),
        "[a-z_.]{0,20}",
        any::<String>(),
    ]
}

fn setting_value() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0".to_string()),
        Just("1".to_string()),
        Just("-1".to_string()),
        Just("20M".to_string()),
        Just("1.5G".to_string()),
        Just("512k".to_string()),
        Just("16T".to_string()),
        Just("99999999999999999999T".to_string()),
        Just("18446744073709551615".to_string()),
        Just("9223372036854775808".to_string()),
        Just("1e9".to_string()),
        Just(".".to_string()),
        Just("1..2".to_string()),
        Just("true".to_string()),
        Just("OFF".to_string()),
        Just("dark".to_string()),
        Just("read-back".to_string()),
        Just("overwrite-if-newer".to_string()),
        Just("".to_string()),
        "[0-9.]{0,25}[a-zA-Z/]{0,5}",
        any::<String>(),
    ]
}

fn remotes_text() -> impl Strategy<Value = String> {
    let key = prop_oneof![
        Just("name"),
        Just("type"),
        Just("host"),
        Just("port"),
        Just("user"),
        Just("auth"),
        Just("key_file"),
        Just("root"),
        Just("proxy_jump"),
        Just("security"),
        Just("pinned_cert_sha256"),
        Just("provider"),
        Just("endpoint"),
        Just("region"),
        Just("access_key"),
        Just("bucket"),
        Just("prefix"),
        Just("mode"),
        Just("path"),
        Just("max_connections"),
        Just("version"),
        Just("password"),
        Just("secret_key"),
    ];
    let val = prop_oneof![
        Just("\"sftp\"".to_string()),
        Just("\"ftp\"".to_string()),
        Just("\"s3\"".to_string()),
        Just("\"storj\"".to_string()),
        Just("\"local\"".to_string()),
        Just("\"Hunter2secret\"".to_string()),
        Just("\"key-file\"".to_string()),
        Just("\"a:b\"".to_string()),
        Just("\"../..\"".to_string()),
        value(),
    ];
    let line = prop_oneof![
        8 => (key, val).prop_map(|(k, v)| format!("{k} = {v}")),
        3 => Just("[[remote]]".to_string()),
        1 => Just("[remote]".to_string()),
        1 => Just("[[remotes]]".to_string()),
        1 => any::<String>().prop_map(|s| s.replace(['\n', '\r'], " ")),
    ];
    proptest::collection::vec(line, 0..20).prop_map(|v| v.join("\n"))
}

fn remotes_case(bytes: &[u8]) -> Check {
    let (_dir, paths) = paths();
    remotes_case_in(&paths, bytes)
}

fn remotes_case_in(paths: &Paths, bytes: &[u8]) -> Check {
    std::fs::write(paths.remotes_file(), bytes).unwrap();
    match Remotes::load(paths) {
        Ok(r) => {
            // SEC-1: whatever else the file said, what we keep and write back holds no password.
            r.save(paths).map_err(|e| TestCaseError::fail(format!("cannot be saved: {e}")))?;
            let text = std::fs::read_to_string(paths.remotes_file()).unwrap();
            for line in text.lines() {
                let key = line.split('=').next().unwrap_or("").trim();
                prop_assert!(!matches!(key, "password" | "secret_key"), "a password would be written back: {line}");
            }
            // Written back and read again: the same entries in use, the same set aside, none lost.
            let back: Remotes =
                toml::from_str(&text).map_err(|e| TestCaseError::fail(format!("cannot be re-read: {e}")))?;
            prop_assert_eq!(back.list.len(), r.list.len() + r.rejected.len());
            let again = Remotes::load(paths).map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert_eq!(&again, &r);
            // Every name in use passed the check and is the only one of its kind.
            for (i, x) in r.list.iter().enumerate() {
                prop_assert!(validate_remote_name(&x.name).is_ok(), "{:?} is in use", x.name);
                prop_assert!(!r.list[..i].iter().any(|y| y.name.eq_ignore_ascii_case(&x.name)), "{:?} twice", x.name);
            }
            prop_assert_eq!(r.problems().len(), r.rejected.len());
            for n in ["", "x", "dup", &"y".repeat(300)] {
                let _ = r.get(n);
            }
        }
        Err(e) => prop_assert!(!e.to_string().is_empty()),
    }
    Ok(())
}

fn names_case(base: &str, taken: &[String]) -> Check {
    let mut r = Remotes::default();
    for t in taken {
        let _ = r.upsert(Remote { name: t.clone(), kind: RemoteKind::Local { path: "/x".into() }, max_connections: 0 });
    }
    for remote in &r.list {
        prop_assert!(validate_remote_name(&remote.name).is_ok(), "an unusable name was stored: {:?}", remote.name);
    }
    // A name derived from anything is usable and free, and stays so when taken in turn.
    for _ in 0..3 {
        let name = r.unique_name(base);
        prop_assert!(validate_remote_name(&name).is_ok(), "{base:?} gave the unusable name {name:?}");
        prop_assert!(r.get(&name).is_none(), "{name:?} is already taken");
        prop_assert!(!name.contains([':', '/', '\\']));
        r.upsert(Remote { name, kind: RemoteKind::Local { path: "/x".into() }, max_connections: 0 }).unwrap();
    }
    Ok(())
}

fn size_case(text: &str) -> Check {
    if let Some(n) = parse_size(text) {
        // Only digits, a dot and a unit can be a size.
        prop_assert!(text.trim().starts_with(|c: char| c.is_ascii_digit() || c == '.'), "{text:?} was read as {n}");
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    #[test]
    fn settings_files_give_usable_values_or_an_error(text in settings_text()) {
        load_case(text.as_bytes())?;
    }

    #[test]
    fn raw_bytes_as_settings_or_remotes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
        load_case(&bytes)?;
        remotes_case(&bytes)?;
    }

    #[test]
    fn setting_values_from_the_command_line_stay_in_range(steps in proptest::collection::vec((setting_key(), setting_value()), 1..6)) {
        set_case(&steps)?;
    }

    #[test]
    fn remotes_files_never_panic_or_keep_passwords(text in remotes_text()) {
        remotes_case(text.as_bytes())?;
    }

    #[test]
    fn remote_names_are_always_usable(
        base in prop_oneof![any::<String>(), "[a-zA-Z0-9 ._:/\\\\-]{0,12}", Just("local".to_string()), Just("dup".to_string())],
        taken in proptest::collection::vec(prop_oneof![Just("dup".to_string()), Just("DUP-2".to_string()), Just("remote-".to_string()), "[a-z]{2,4}", any::<String>()], 0..5),
    ) {
        names_case(&base, &taken)?;
    }

    #[test]
    fn sizes_never_panic(text in setting_value()) {
        size_case(&text)?;
    }
}

fn store_case(bytes: &[u8]) -> Check {
    let (_dir, paths) = paths();
    store_case_in(&paths, bytes)
}

fn store_case_in(paths: &Paths, bytes: &[u8]) -> Check {
    std::fs::write(paths.secrets_file(), bytes).unwrap();
    match EncryptedFileStore::open(paths, "passphrase") {
        // Only a file this program wrote with this passphrase opens.
        Ok(_) => return Err(TestCaseError::fail("a damaged secrets file was accepted")),
        Err(e) => {
            let text = e.to_string();
            prop_assert!(matches!(e, ConfigError::Secret(_) | ConfigError::Read(..)), "{text}");
            prop_assert!(!text.contains("passphrase\"") && !text.is_empty());
        }
    }
    // A damaged file is left as it is for the user to recover.
    prop_assert_eq!(std::fs::read(paths.secrets_file()).unwrap(), bytes);
    Ok(())
}

fn secrets_file() -> impl Strategy<Value = Vec<u8>> {
    let b64 = prop_oneof![
        Just("".to_string()),
        Just("AAAA".to_string()),
        Just("AAAAAAAAAAAAAAAAAAAAAA==".to_string()),
        Just("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string()),
        Just("!!!".to_string()),
        "[A-Za-z0-9+/]{0,44}={0,2}",
    ];
    prop_oneof![
        3 => (prop_oneof![Just("LSYNC1"), Just("LSYNC2"), Just("lsync1"), Just("")], proptest::collection::vec(b64, 0..5))
            .prop_map(|(magic, parts)| format!("{magic} {}", parts.join(" ")).into_bytes()),
        1 => proptest::collection::vec(any::<u8>(), 0..200),
    ]
}

proptest! {
    // Each well-formed case costs one key derivation, which is slow on purpose.
    #![proptest_config(ProptestConfig::with_cases(40))]

    #[test]
    fn damaged_secrets_files_are_refused(bytes in secrets_file()) {
        store_case(&bytes)?;
    }
}

#[test]
fn a_secrets_file_survives_only_untouched() {
    let (_dir, paths) = paths();
    let store = EncryptedFileStore::open(&paths, "passphrase").unwrap();
    store.set("remote/a/password", "Hunter2secret").unwrap();
    let good = std::fs::read(paths.secrets_file()).unwrap();
    assert!(!String::from_utf8_lossy(&good).contains("Hunter2secret"));
    assert_eq!(
        EncryptedFileStore::open(&paths, "passphrase").unwrap().get("remote/a/password").unwrap().as_deref(),
        Some("Hunter2secret")
    );
    assert!(EncryptedFileStore::open(&paths, "other").is_err());
    // Flip one bit in a few places: salt, nonce, ciphertext.
    for at in [8, good.len() / 2, good.len() - 3] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        std::fs::write(paths.secrets_file(), &bad).unwrap();
        assert!(EncryptedFileStore::open(&paths, "passphrase").is_err(), "a changed byte at {at} went unnoticed");
    }
    // Cut short.
    std::fs::write(paths.secrets_file(), &good[..good.len() / 2]).unwrap();
    assert!(EncryptedFileStore::open(&paths, "passphrase").is_err());
}

#[test]
fn settings_out_of_range_are_brought_back() {
    let (_dir, paths) = paths();
    std::fs::write(
        paths.settings_file(),
        "[transfers]\nmax_connections_per_file = 9999\ninitial_connections = 0\nsegment_threshold_mib = 18446744073709551615\nmemory_mib = 0\nretries = 4294967295\n[sync]\ndelete_guard_percent = 255\n",
    )
    .ok();
    match Settings::load(&paths) {
        Ok(s) => {
            assert_eq!(s.transfers.max_connections_per_file, 32);
            assert_eq!(s.transfers.initial_connections, 1);
            assert_eq!(s.transfers.memory_mib, 64);
            assert_eq!(s.transfers.retries, 50);
            assert_eq!(s.sync.delete_guard_percent, 100);
        }
        // TOML integers are signed 64-bit: the largest unsigned value is a parse error.
        Err(e) => assert!(e.to_string().contains("settings"), "{e}"),
    }
    for (text, why) in [
        ("version = 2", "newer"),
        ("[transfers]\nretries = -1", "retries"),
        ("[ui]\nappearance = \"pink\"", "appearance"),
    ] {
        std::fs::write(paths.settings_file(), text).unwrap();
        let e = Settings::load(&paths).unwrap_err().to_string();
        assert!(e.contains(why), "{text}: {e}");
    }
}

/// The same checks without the file: what `load` does after reading.
fn parsed_settings_case(text: &str) -> Check {
    if let Ok(mut s) = toml::from_str::<Settings>(text) {
        s.clamp();
        usable(&s)?;
    }
    Ok(())
}

/// Long run: `cargo test -p ls-config --test fuzz_config -- --ignored`
///
/// Reading a file costs a few milliseconds here, so the properties that go
/// through real files run 5,000 cases and their parsing runs 50,000 in memory.
#[test]
#[ignore = "long run: 50,000 cases per property in memory, 5,000 through files, 500 secrets files"]
fn long_run_50k() {
    let run = |cases: u32, f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() }))
    };
    let (_dir, paths) = paths();
    run(50_000, &|r| r.run(&settings_text(), |t| parsed_settings_case(&t)).unwrap());
    run(50_000, &|r| r.run(&any::<String>(), |t| parsed_settings_case(&t)).unwrap());
    run(5_000, &|r| r.run(&settings_text(), |t| load_case_in(&paths, t.as_bytes())).unwrap());
    run(50_000, &|r| {
        r.run(&proptest::collection::vec((setting_key(), setting_value()), 1..6), |s| set_case(&s)).unwrap()
    });
    run(5_000, &|r| r.run(&remotes_text(), |t| remotes_case_in(&paths, t.as_bytes())).unwrap());
    run(50_000, &|r| {
        r.run(&remotes_text(), |t| {
            let _ = toml::from_str::<Remotes>(&t);
            Ok(())
        })
        .unwrap()
    });
    run(50_000, &|r| {
        r.run(&(any::<String>(), proptest::collection::vec(any::<String>(), 0..4)), |(b, t)| names_case(&b, &t))
            .unwrap()
    });
    run(50_000, &|r| r.run(&setting_value(), |t| size_case(&t)).unwrap());
    run(500, &|r| r.run(&secrets_file(), |b| store_case_in(&paths, &b)).unwrap());
}
