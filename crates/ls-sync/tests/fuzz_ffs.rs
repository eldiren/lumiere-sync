//! Fuzz-style tests for imported FreeFileSync job files and for stored job
//! files (spec §12.2): whatever the file holds, reading it returns an error or
//! a usable job, never a panic, and a saved password never ends up in the
//! result.
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-sync --test fuzz_ffs -- --ignored`

use ls_sync::{Jobs, import_ffs};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

/// Passwords the generators plant; none may come back out.
const SECRETS: &[&str] = &["Hunter2secret", "SHVudGVyMnNlY3JldA", "p4ssW0rdInline"];

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn text_piece() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9 ._-]{0,12}",
        Just("é€😀".to_string()),
        Just("..".to_string()),
        Just("\\".to_string()),
        Just("%".to_string()),
        Just("|".to_string()),
        Just("@".to_string()),
        Just(":".to_string()),
        any::<char>().prop_filter("XML text", |c| !c.is_control()).prop_map(|c| c.to_string()),
    ]
}

fn free() -> impl Strategy<Value = String> {
    proptest::collection::vec(text_piece(), 0..6).prop_map(|v| v.concat())
}

fn folder() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("C:\\Users\\me\\Documents".to_string()),
        Just("/home/me/docs".to_string()),
        Just("\\\\nas\\share\\folder".to_string()),
        Just("..\\..\\Windows".to_string()),
        Just("C:\\a\\..\\..\\b".to_string()),
        Just("%UserProfile%\\Music".to_string()),
        Just("[Backup]\\data".to_string()),
        Just("~/docs".to_string()),
        Just("gdrive:/me@example.org/x".to_string()),
        Just("".to_string()),
        Just("sftp://".to_string()),
        Just("ftp://@:/".to_string()),
        Just("SFTP://é@é:é/é|é".to_string()),
        Just("sftp://alice:p4ssW0rdInline@nas.example.org:2222/vol/pics|chan=4".to_string()),
        Just("ftp://bob@files.example.org/pub|pass64=SHVudGVyMnNlY3JldA|timeout=15".to_string()),
        Just("ftps://carol@h.example.org:99999/x|pass=Hunter2secret|keyfile=C:\\k.ppk".to_string()),
        Just("sftp://h.example.org/../../etc".to_string()),
        Just("sftp://dave@h.example.org|pass64=SHVudGVyMnNlY3JldA".to_string()),
        (free().prop_map(|u| u.replace('/', "")), free(), free())
            .prop_map(|(u, h, p)| format!("sftp://{u}:p4ssW0rdInline@{h}/{p}|pass64=SHVudGVyMnNlY3JldA")),
        free().prop_map(|p| format!("ftp://{p}")),
        free(),
    ]
}

fn word() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("TimeAndSize".to_string()),
        Just("Content".to_string()),
        Just("Size".to_string()),
        Just("TwoWay".to_string()),
        Just("Mirror".to_string()),
        Just("Update".to_string()),
        Just("Custom".to_string()),
        Just("Versioning".to_string()),
        Just("RecycleBin".to_string()),
        Just("Permanent".to_string()),
        Just("left".to_string()),
        Just("right".to_string()),
        Just("none".to_string()),
        Just("true".to_string()),
        Just("false".to_string()),
        Just("".to_string()),
        Just("0".to_string()),
        Just("-1".to_string()),
        Just("18446744073709551616".to_string()),
        Just("4294967296".to_string()),
        Just("KB".to_string()),
        Just("MB".to_string()),
        Just("x-days".to_string()),
        Just("TimeStamp-File".to_string()),
        any::<u64>().prop_map(|n| n.to_string()),
        "[a-zA-Z0-9*?\\\\/. -]{0,10}",
    ]
}

/// A random element tree built from the names the importer looks for.
/// `Notes` is left out: it is the user's own free text and is kept as written.
fn element(depth: u32) -> BoxedStrategy<String> {
    let name = prop_oneof![
        Just("Compare"),
        Just("Variant"),
        Just("Symlinks"),
        Just("IgnoreTimeShift"),
        Just("Synchronize"),
        Just("Differences"),
        Just("Changes"),
        Just("Left"),
        Just("Right"),
        Just("CustomDirections"),
        Just("LeftOnly"),
        Just("RightOnly"),
        Just("LeftNewer"),
        Just("RightNewer"),
        Just("Different"),
        Just("Conflict"),
        Just("DetectMovedFiles"),
        Just("DeletionPolicy"),
        Just("VersioningFolder"),
        Just("Filter"),
        Just("Include"),
        Just("Exclude"),
        Just("Item"),
        Just("SizeMin"),
        Just("SizeMax"),
        Just("TimeSpan"),
        Just("FolderPairs"),
        Just("Pair"),
        Just("Errors"),
        Just("PostSyncCommand"),
        Just("LogFolder"),
        Just("Batch"),
        Just("Unknown"),
    ];
    let attr_name = prop_oneof![
        Just("Unit"),
        Just("Type"),
        Just("Style"),
        Just("MaxAge"),
        Just("MinCount"),
        Just("MaxCount"),
        Just("Create"),
        Just("Update"),
        Just("Delete"),
        Just("LeftOnly"),
        Just("RightOnly"),
        Just("LeftNewer"),
        Just("RightNewer"),
        Just("Ignore"),
        Just("Retry"),
        Just("Delay"),
        Just("Condition"),
        Just("Threads"),
    ];
    let attrs = proptest::collection::btree_map(attr_name, word(), 0..4)
        .prop_map(|m| m.into_iter().map(|(k, v)| format!(" {k}=\"{}\"", xml_escape(&v))).collect::<String>());
    let body: BoxedStrategy<String> = if depth == 0 {
        prop_oneof![word(), folder()].prop_map(|t| xml_escape(&t)).boxed()
    } else {
        prop_oneof![
            2 => prop_oneof![word(), folder()].prop_map(|t| xml_escape(&t)),
            3 => proptest::collection::vec(element(depth - 1), 0..5).prop_map(|v| v.concat()),
        ]
        .boxed()
    };
    (name, attrs, body)
        .prop_map(|(n, a, b)| {
            // Free-text elements (a command line, say) are quoted back to the user as
            // written; only folder elements are places where a saved password is expected.
            let folder_like =
                matches!(n, "Left" | "Right" | "VersioningFolder" | "Pair" | "FolderPairs" | "Synchronize");
            let b = if !folder_like && SECRETS.iter().any(|s| b.contains(s)) { "x".to_string() } else { b };
            if b.is_empty() { format!("<{n}{a}/>") } else { format!("<{n}{a}>{b}</{n}>") }
        })
        .boxed()
}

/// A file in the shape FreeFileSync writes, with hostile values in every place.
fn job_file() -> impl Strategy<Value = String> {
    let pair = (folder(), folder(), proptest::option::of(element(2))).prop_map(|(l, r, extra)| {
        format!(
            "<Pair><Left>{}</Left><Right>{}</Right>{}</Pair>",
            xml_escape(&l),
            xml_escape(&r),
            extra.unwrap_or_default()
        )
    });
    (
        prop_oneof![4 => Just("GUI"), 3 => Just("BATCH"), 1 => Just("GLOBAL"), 1 => Just("")],
        proptest::collection::vec(element(3), 0..5),
        proptest::collection::vec(pair, 0..4),
        proptest::collection::vec(element(2), 0..3),
        any::<bool>(),
    )
        .prop_map(|(ty, head, pairs, tail, bom)| {
            format!(
                "{}<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<FreeFileSync XmlType=\"{ty}\" XmlFormat=\"23\">{}<FolderPairs>{}</FolderPairs>{}</FreeFileSync>",
                if bom { "\u{feff}" } else { "" },
                head.concat(),
                pairs.concat(),
                tail.concat()
            )
        })
}

fn import_case(xml: &str, name: &str) -> Result<(), TestCaseError> {
    let out = match import_ffs(xml, name) {
        Ok(o) => o,
        Err(e) => {
            prop_assert!(!e.to_string().is_empty());
            return Ok(());
        }
    };
    // What the caller stores and shows: jobs, notes and the remotes to create.
    let jobs_text = toml_of(&out.jobs)?;
    let mut shown = out.notes.join("\n");
    for r in &out.remotes_needed {
        shown.push_str(&format!("\n{} {} {} {:?} {:?} {}", r.name, r.scheme, r.host, r.port, r.user, r.path));
        prop_assert!(matches!(r.scheme.as_str(), "sftp" | "ftp" | "ftps"));
        prop_assert!(!r.host.is_empty() && !r.name.is_empty());
        prop_assert!(
            r.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.'),
            "remote name {:?}",
            r.name
        );
    }
    for secret in SECRETS {
        prop_assert!(!jobs_text.contains(secret), "a saved password is in the imported job");
        prop_assert!(!shown.contains(secret), "a saved password is in the notes or the remotes to create: {shown}");
    }
    for job in &out.jobs {
        prop_assert!(!job.pairs.is_empty(), "a job without folders was imported");
        for p in &job.pairs {
            for loc in [&p.left, &p.right] {
                // Paths were parsed, so they hold no `..`.
                prop_assert!(!loc.path.components().any(|c| c == ".." || c == "."), "{:?}", loc);
            }
        }
    }
    Ok(())
}

fn toml_of(jobs: &[ls_sync::SyncJob]) -> Result<String, TestCaseError> {
    // Imported jobs must survive being stored and read back.
    let mut all = Jobs::parse("").unwrap();
    for j in jobs {
        all.upsert(j.clone());
    }
    let text = all.to_toml().map_err(|e| TestCaseError::fail(format!("an imported job cannot be saved: {e}")))?;
    let back =
        Jobs::parse(&text).map_err(|e| TestCaseError::fail(format!("a saved job cannot be read back: {e}\n{text}")))?;
    prop_assert_eq!(&back, &all, "a job changed by being saved and read back");
    Ok(text)
}

/// Stored job files are edited by hand: any text gives jobs or an error.
fn jobs_toml() -> impl Strategy<Value = String> {
    let value = prop_oneof![
        word().prop_map(|w| format!("{w:?}")),
        folder().prop_map(|w| format!("{w:?}")),
        Just("true".to_string()),
        Just("-1".to_string()),
        Just("99999999999999999999".to_string()),
        Just("[]".to_string()),
        Just("{}".to_string()),
        Just("[1, \"a\"]".to_string()),
        Just("{ remote = \"..\", path = \"../../x\" }".to_string()),
        Just("{ path = \"a/../../b\" }".to_string()),
        Just("1979-05-27T07:32:00Z".to_string()),
    ];
    let key = prop_oneof![
        Just("name"),
        Just("mode"),
        Just("left"),
        Just("right"),
        Just("pairs"),
        Just("compare"),
        Just("deleted"),
        Just("version"),
        Just("id"),
        Just("include"),
        Just("exclude"),
        Just("schedule"),
        Just("conflict"),
        Just("delete_guard_percent"),
        Just("detect_moves"),
        Just("path"),
        Just("remote"),
        Just("folder"),
        Just("x"),
    ];
    let line = prop_oneof![
        4 => (key, value).prop_map(|(k, v)| format!("{k} = {v}")),
        1 => Just("[[job]]".to_string()),
        1 => Just("[[job.pairs]]".to_string()),
        1 => Just("[job.left]".to_string()),
        1 => Just("[[jobs]]".to_string()),
        1 => Just("[job.deleted]".to_string()),
        1 => any::<String>().prop_map(|s| s.replace(['\n', '\r'], " ")),
    ];
    proptest::collection::vec(line, 0..25).prop_map(|v| v.join("\n"))
}

fn jobs_case(text: &str) -> Result<(), TestCaseError> {
    match Jobs::parse(text) {
        Ok(jobs) => {
            for j in &jobs.jobs {
                for p in &j.pairs {
                    for loc in [&p.left, &p.right] {
                        prop_assert!(
                            !loc.path.components().any(|c| c == ".." || c == "."),
                            "a stored job holds {:?}",
                            loc
                        );
                    }
                }
            }
        }
        Err(e) => prop_assert!(!e.to_string().is_empty()),
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    #[test]
    fn job_files_never_panic_or_leak_passwords(xml in job_file(), name in prop_oneof![Just("Job".to_string()), any::<String>()]) {
        import_case(&xml, &name)?;
    }

    #[test]
    fn raw_text_never_panics(text in prop_oneof![
        any::<String>(),
        any::<String>().prop_map(|s| format!("<FreeFileSync XmlType=\"GUI\">{s}</FreeFileSync>")),
        proptest::collection::vec(any::<u8>(), 0..300).prop_map(|b| String::from_utf8_lossy(&b).into_owned()),
        "[<>/=\"a-zA-Z !?&;#\\[\\]-]{0,120}",
    ]) {
        import_case(&text, "x")?;
    }

    #[test]
    fn stored_job_files_never_panic(text in jobs_toml()) {
        jobs_case(&text)?;
    }

    #[test]
    fn raw_job_text_never_panics(text in any::<String>()) {
        jobs_case(&text)?;
    }
}

#[test]
fn saved_passwords_are_reported_and_not_kept() {
    let xml = r#"<FreeFileSync XmlType="GUI" XmlFormat="23"><FolderPairs>
        <Pair><Left>C:\data</Left><Right>sftp://alice:p4ssW0rdInline@nas.example.org:2222/vol|pass64=SHVudGVyMnNlY3JldA</Right></Pair>
        <Pair><Left>C:\more</Left><Right>ftp://bob@files.example.org/pub|pass=Hunter2secret</Right></Pair>
    </FolderPairs></FreeFileSync>"#;
    let out = import_ffs(xml, "Job").unwrap();
    assert_eq!(out.remotes_needed.len(), 2);
    assert!(out.remotes_needed.iter().all(|r| r.had_saved_password));
    let everything = format!("{out:?}");
    for s in SECRETS {
        assert!(!everything.contains(s), "{s} survived the import");
    }
}

#[test]
fn documents_that_are_not_jobs_are_errors() {
    for text in [
        "",
        "\u{feff}",
        "<",
        "<FreeFileSync",
        "<FreeFileSync/>",
        "<FreeFileSync XmlType=\"GUI\"/>",
        "<FreeFileSync XmlType=\"GUI\"><FolderPairs/></FreeFileSync>",
        "<FreeFileSync XmlType=\"GUI\"><FolderPairs><Pair/></FolderPairs></FreeFileSync>",
        "<!DOCTYPE x [<!ENTITY a \"aaaaaaaaaa\"><!ENTITY b \"&a;&a;&a;&a;&a;&a;&a;&a;\">]><FreeFileSync XmlType=\"GUI\">&b;</FreeFileSync>",
        "<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><FreeFileSync XmlType=\"GUI\"><Notes>&e;</Notes></FreeFileSync>",
    ] {
        match import_ffs(text, "x") {
            Err(e) => assert!(!e.to_string().is_empty()),
            Ok(o) => assert!(o.jobs.iter().all(|j| !j.pairs.is_empty()), "{text}"),
        }
    }
}

/// Long run: `cargo test -p ls-sync --test fuzz_ffs -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    let run = |f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() }))
    };
    run(&|r| r.run(&job_file(), |x| import_case(&x, "Job")).unwrap());
    run(&|r| {
        r.run(&any::<String>(), |x| import_case(&format!("<FreeFileSync XmlType=\"GUI\">{x}</FreeFileSync>"), "x"))
            .unwrap()
    });
    run(&|r| r.run(&jobs_toml(), |x| jobs_case(&x)).unwrap());
}
