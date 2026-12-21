//! Property tests for imported connection files: rclone's configuration and
//! FileZilla's site list (spec §9, §12.2). Whatever the file holds, importing
//! it does not panic, every remote that comes out has a usable and unique
//! name, and a saved password is only ever in the list of secrets that goes
//! to the keychain, never in the remote itself or in a note.
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-remotes --lib fuzz -- --ignored`

use super::*;
use ls_config::validate_remote_name;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

type Check = Result<(), TestCaseError>;

/// Planted in every place a file keeps a secret.
const SECRETS: &[&str] = &["Hunter2secret", "SessionTok3n", "Gr4ntGr4ntGr4nt", "K3yPassphrase", "S3cretAccessKey"];

fn obscure(plain: &str, iv: [u8; 16]) -> String {
    let mut buf = plain.as_bytes().to_vec();
    let mut c = ctr::Ctr128BE::<aes::Aes256>::new_from_slices(&RCLONE_KEY, &iv).unwrap();
    c.apply_keystream(&mut buf);
    let mut raw = iv.to_vec();
    raw.extend(buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

fn odd_name() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9 ._-]{0,10}",
        Just("local".to_string()),
        Just("HTTP".to_string()),
        Just("C".to_string()),
        Just("".to_string()),
        Just("-".to_string()),
        Just(" . ".to_string()),
        Just("a:b/c\\d".to_string()),
        Just("../..".to_string()),
        Just("dup".to_string()),
        Just("DUP".to_string()),
        Just("dup-2".to_string()),
        Just("é".to_string()),
        Just("名前".to_string()),
        Just("x".repeat(300)),
        any::<String>().prop_map(|s| s.replace(['\n', '\r', '[', ']'], "")),
    ]
}

fn plain_value() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9./:_-]{0,16}",
        Just("true".to_string()),
        Just("false".to_string()),
        Just("65536".to_string()),
        Just("-1".to_string()),
        Just("22".to_string()),
        Just("AWS".to_string()),
        Just("Storj".to_string()),
        Just("other:path".to_string()),
        Just("/data/stuff".to_string()),
        Just("C:\\data".to_string()),
        Just("".to_string()),
        any::<String>().prop_map(|s| s.replace(['\n', '\r'], "")),
    ]
}

fn rclone_conf() -> impl Strategy<Value = String> {
    let ty = prop_oneof![
        Just("sftp"),
        Just("ftp"),
        Just("s3"),
        Just("storj"),
        Just("tardigrade"),
        Just("local"),
        Just("alias"),
        Just("drive"),
        Just("crypt"),
        Just(""),
        Just("SFTP"),
    ];
    let line = prop_oneof![
        4 => (prop_oneof![
            Just("host"), Just("user"), Just("port"), Just("key_file"), Just("key_pem"), Just("tls"), Just("explicit_tls"),
            Just("provider"), Just("endpoint"), Just("region"), Just("access_key_id"), Just("env_auth"), Just("remote"),
            Just("type"), Just("unknown"),
        ], plain_value()).prop_map(|(k, v)| format!("{k} = {v}")),
        2 => (prop_oneof![Just("pass"), Just("key_file_pass")], any::<[u8; 16]>(), any::<bool>())
            .prop_map(|(k, iv, pad)| {
                let secret = if k == "pass" { SECRETS[0] } else { SECRETS[3] };
                format!("{k} = {}{}", obscure(secret, iv), if pad { "==" } else { "" })
            }),
        1 => Just(format!("secret_access_key = {}", SECRETS[4])),
        1 => Just(format!("session_token = {}", SECRETS[1])),
        1 => Just(format!("access_grant = {}", SECRETS[2])),
        1 => Just(format!("token = {{\"access_token\":\"{}\"}}", SECRETS[1])),
        1 => Just("pass = not-base64-at-all!".to_string()),
        1 => Just("pass = AAAA".to_string()),
        1 => Just("; a comment".to_string()),
        1 => Just("no equals sign".to_string()),
        1 => Just("= no key".to_string()),
    ];
    let section = (odd_name(), ty, proptest::collection::vec(line, 0..8))
        .prop_map(|(name, ty, lines)| format!("[{name}]\ntype = {ty}\n{}\n", lines.join("\n")));
    proptest::collection::vec(section, 0..6).prop_map(|v| v.concat())
}

fn xml_escape(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn remote_dir() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("1 0 4 home 2 me".to_string()),
        Just("1 0 2 .. 2 .. 3 etc".to_string()),
        Just("1 0 18446744073709551615 x".to_string()),
        Just("1 0 99 short".to_string()),
        Just("1 0 1 é 2 éé 1".to_string()),
        Just("1 0 0  0  0 ".to_string()),
        Just("1 0 3 a b 1 c".to_string()),
        Just("1".to_string()),
        Just("".to_string()),
        Just("1 0 -1 x".to_string()),
        proptest::collection::vec(prop_oneof![(0usize..6).prop_map(|n| n.to_string()), "[a-zé /.]{0,5}"], 0..8)
            .prop_map(|v| v.join(" ")),
        any::<String>(),
    ]
}

fn site() -> impl Strategy<Value = String> {
    let pass = prop_oneof![
        Just(String::new()),
        Just(format!("<Pass encoding=\"base64\">{}</Pass>", b64(SECRETS[0]))),
        Just(format!("<Pass>{}</Pass>", SECRETS[0])),
        Just(format!("<Pass encoding=\"crypt\" pubkey=\"abc\">{}</Pass>", b64(SECRETS[0]))),
        Just("<Pass encoding=\"base64\">!!!not base64</Pass>".to_string()),
        Just("<Pass encoding=\"base64\">/w==</Pass>".to_string()),
        Just("<Pass/>".to_string()),
    ];
    let mark = (odd_name(), plain_value(), remote_dir()).prop_map(|(name, local, remote)| {
        format!(
            "<Bookmark><Name>{}</Name><LocalDir>{}</LocalDir><RemoteDir>{}</RemoteDir><SyncBrowsing>1</SyncBrowsing></Bookmark>",
            xml_escape(&name),
            xml_escape(&local),
            xml_escape(&remote)
        )
    });
    (
        odd_name(),
        plain_value(),
        prop_oneof![Just("0"), Just("1"), Just("3"), Just("4"), Just("6"), Just("7"), Just(""), Just("x")],
        prop_oneof![Just("0"), Just("1"), Just("2"), Just("3"), Just("5"), Just("")],
        plain_value(),
        pass,
        remote_dir(),
        plain_value(),
        proptest::collection::vec(mark, 0..3),
    )
        .prop_map(|(name, host, proto, logon, user, pass, dir, port, marks)| {
            format!(
                "<Server><Host>{}</Host><Port>{}</Port><Protocol>{proto}</Protocol><Logontype>{logon}</Logontype><User>{}</User>{pass}<Name>{}</Name><RemoteDir>{}</RemoteDir>{}</Server>",
                xml_escape(&host),
                xml_escape(&port),
                xml_escape(&user),
                xml_escape(&name),
                xml_escape(&dir),
                marks.concat()
            )
        })
}

fn sitemanager() -> impl Strategy<Value = String> {
    let folder = (odd_name(), proptest::collection::vec(site(), 0..3))
        .prop_map(|(n, sites)| format!("<Folder expanded=\"1\">{}{}</Folder>", xml_escape(&n), sites.concat()));
    proptest::collection::vec(prop_oneof![site(), folder], 0..5)
        .prop_map(|v| format!("<?xml version=\"1.0\"?><FileZilla3><Servers>{}</Servers></FileZilla3>", v.concat()))
}

fn existing() -> Remotes {
    let mut r = Remotes::default();
    r.upsert(Remote { name: "dup".into(), kind: RemoteKind::Local { path: "/x".into() }, max_connections: 0 }).unwrap();
    r
}

/// What must hold for anything an import returns.
fn check(out: &Imported, before: &Remotes) -> Check {
    let mut all = before.clone();
    for (remote, secrets) in &out.remotes {
        prop_assert!(validate_remote_name(&remote.name).is_ok(), "unusable remote name {:?}", remote.name);
        prop_assert!(all.get(&remote.name).is_none(), "the name {:?} is used twice", remote.name);
        all.upsert(remote.clone()).unwrap();
        // The remote is what gets written to remotes.toml.
        let stored = format!("{} {remote:?}", serde_json::to_string(remote).unwrap());
        for s in SECRETS {
            prop_assert!(!stored.contains(s), "a secret is stored in the remote: {stored}");
        }
        for (field, value) in secrets {
            prop_assert!(!field.is_empty() && !value.is_empty(), "an empty secret {field:?}");
        }
    }
    for b in &out.bookmarks {
        prop_assert!(!b.name.trim().is_empty());
        for (remote, path) in
            std::iter::once((&b.remote, &b.path)).chain(b.left.as_ref().map(|left| (&left.remote, &left.path)))
        {
            prop_assert!(remote.is_empty() || all.get(remote).is_some(), "a bookmark on no remote: {b:?}");
            prop_assert!(ls_vfs::VPath::parse(path).is_ok_and(|p| p.as_str() == path), "{b:?}");
        }
        prop_assert!(!b.together || b.left.is_some(), "{b:?}");
    }
    for note in &out.notes {
        for s in SECRETS {
            prop_assert!(!note.contains(s), "a secret is shown in a note: {note}");
        }
    }
    Ok(())
}

fn rclone_case(text: &str) -> Check {
    check(&import_rclone(text, &existing()), &existing())?;
    check(&import_rclone(text, &Remotes::default()), &Remotes::default())
}

fn filezilla_case(xml: &str) -> Check {
    check(&import_filezilla(xml, &existing()), &existing())?;
    let out = import_filezilla(xml, &Remotes::default());
    prop_assert!(!out.remotes.is_empty() || !out.notes.is_empty(), "nothing imported and nothing said");
    check(&out, &Remotes::default())
}

fn path_case(encoded: &str) -> Check {
    let p = filezilla_path(encoded);
    prop_assert!(p.is_empty() || p.starts_with('/'), "{p:?}");
    prop_assert!(p.len() <= encoded.len() + 1, "the path grew: {p:?} from {encoded:?}");
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    #[test]
    fn rclone_files_never_panic_or_keep_secrets(text in rclone_conf()) {
        rclone_case(&text)?;
    }

    #[test]
    fn filezilla_files_never_panic_or_keep_secrets(xml in sitemanager()) {
        filezilla_case(&xml)?;
    }

    #[test]
    fn raw_text_never_panics(text in prop_oneof![
        any::<String>(),
        proptest::collection::vec(any::<u8>(), 0..300).prop_map(|b| String::from_utf8_lossy(&b).into_owned()),
        "[\\[\\]=#; a-z\n]{0,80}",
        "[<>/=\"a-zA-Z !?&;]{0,120}",
    ]) {
        rclone_case(&text)?;
        check(&import_filezilla(&text, &existing()), &existing())?;
        path_case(&text)?;
        let _ = rclone_reveal(&text);
    }

    #[test]
    fn filezilla_paths_never_panic(encoded in remote_dir()) {
        path_case(&encoded)?;
    }

    #[test]
    fn reveal_undoes_obscure_and_survives_garbage(plain in any::<String>(), iv in any::<[u8; 16]>(), junk in proptest::collection::vec(any::<u8>(), 0..64)) {
        prop_assert_eq!(rclone_reveal(&obscure(&plain, iv)), Some(plain));
        let _ = rclone_reveal(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&junk));
        let _ = rclone_reveal(&String::from_utf8_lossy(&junk));
    }
}

#[test]
fn secrets_go_to_the_keychain_list_only() {
    let conf = format!(
        "[a]\ntype = sftp\nhost = h\npass = {}\nkey_file_pass = {}\n[b]\ntype = s3\nsecret_access_key = {}\nsession_token = {}\n[c]\ntype = storj\naccess_grant = {}\n[d]\ntype = drive\ntoken = {}\n",
        obscure(SECRETS[0], [1; 16]),
        obscure(SECRETS[3], [2; 16]),
        SECRETS[4],
        SECRETS[1],
        SECRETS[2],
        SECRETS[1],
    );
    let out = import_rclone(&conf, &Remotes::default());
    check(&out, &Remotes::default()).unwrap();
    let kept: Vec<&str> = out.remotes.iter().flat_map(|(_, s)| s.iter().map(|(_, v)| v.as_str())).collect();
    assert_eq!(kept, [SECRETS[0], SECRETS[3], SECRETS[4], SECRETS[1], SECRETS[2]]);
}

#[test]
fn filezilla_paths_one_by_one() {
    assert_eq!(filezilla_path("1 0 4 home 2 me"), "/home/me");
    assert_eq!(filezilla_path("1 0 3 a b 1 c"), "/a b/c");
    assert_eq!(filezilla_path("1 0 1 é 2 éé"), "/é/éé");
    assert_eq!(filezilla_path(""), "");
    assert_eq!(filezilla_path("1"), "");
    assert_eq!(filezilla_path("1 0 99 short"), "/short");
    assert_eq!(filezilla_path("1 0 18446744073709551615 x"), "/x");
}

/// Long run: `cargo test -p ls-remotes --lib fuzz -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    let run = |f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() }))
    };
    run(&|r| r.run(&rclone_conf(), |t| rclone_case(&t)).unwrap());
    run(&|r| r.run(&sitemanager(), |t| filezilla_case(&t)).unwrap());
    run(&|r| r.run(&remote_dir(), |t| path_case(&t)).unwrap());
    run(&|r| {
        r.run(&any::<String>(), |t| {
            rclone_case(&t)?;
            check(&import_filezilla(&t, &existing()), &existing())
        })
        .unwrap()
    });
}
