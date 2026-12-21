//! Property tests for FTP directory listings, which the server writes.
//!
//! Every line goes through the same path as in `list`: a parser, then
//! `item_to_entry`. Whatever the line, nothing panics, and an entry that comes
//! out is one harmless name directly inside the folder that was listed.
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-backend-ftp --lib fuzz -- --ignored`

use super::item_to_entry;
use super::parse::*;
use ls_vfs::VPath;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::collections::HashMap;

// 2024-06-15 12:00:00 UTC
const NOW: i64 = 1_718_452_800_000;

fn nasty_name() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        Just("..".to_string()),
        Just(".".to_string()),
        Just("/".to_string()),
        Just("\\".to_string()),
        Just("../".to_string()),
        Just("\0".to_string()),
        Just(" -> ".to_string()),
        Just(" ".to_string()),
        Just("\t".to_string()),
        Just("C:".to_string()),
        Just("/etc/passwd".to_string()),
        Just("CON".to_string()),
        Just("ü".to_string()),
        Just(";".to_string()),
        Just("=".to_string()),
        "[a-zA-Z0-9._ -]{0,10}",
        any::<char>()
            .prop_filter("lines end at a line break", |c| *c != '\n' && *c != '\r')
            .prop_map(|c| c.to_string()),
    ];
    proptest::collection::vec(piece, 0..6).prop_map(|v| v.concat())
}

fn number() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0".to_string()),
        Just(u64::MAX.to_string()),
        Just("18446744073709551616".to_string()),
        Just("-1".to_string()),
        Just(i64::MAX.to_string()),
        Just(i64::MIN.to_string()),
        Just("".to_string()),
        any::<u32>().prop_map(|n| n.to_string()),
        "[0-9,.]{0,12}",
    ]
}

fn time_val() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("20240229235960".to_string()),
        Just("00000000000000".to_string()),
        Just("99999999999999".to_string()),
        Just("20240101120000.".to_string()),
        Just("20240101120000.123456789".to_string()),
        Just("２０２４０１０１１２００００".to_string()),
        "[0-9]{14}",
        "[0-9]{14}\\.[0-9]{0,6}",
        "[0-9.]{0,20}",
        any::<String>(),
    ]
}

fn mlsx_line() -> impl Strategy<Value = String> {
    let fact = prop_oneof![
        prop_oneof![
            Just("file"),
            Just("dir"),
            Just("cdir"),
            Just("pdir"),
            Just("OS.unix=slink:/x"),
            Just("OS.unix=symlink"),
            Just("")
        ]
        .prop_map(|t| format!("type={t}")),
        number().prop_map(|n| format!("size={n}")),
        number().prop_map(|n| format!("sizd={n}")),
        time_val().prop_map(|t| format!("modify={}", t.replace([';', ' ', '\n', '\r'], ""))),
        number().prop_map(|n| format!("UNIX.mode={n}")),
        "[a-zA-Z0-9]{0,8}".prop_map(|u| format!("unique={u}")),
        Just("perm=".to_string()),
        Just("=".to_string()),
        Just("nofact".to_string()),
        "[a-zé=.]{0,10}",
    ];
    (any::<bool>(), proptest::collection::vec(fact, 0..6), nasty_name())
        .prop_map(|(indent, facts, name)| format!("{}{}; {name}", if indent { " " } else { "" }, facts.join(";")))
}

fn unix_line() -> impl Strategy<Value = String> {
    (
        prop_oneof![
            Just("-rw-r--r--".to_string()),
            Just("drwxr-xr-x".to_string()),
            Just("lrwxrwxrwx".to_string()),
            Just("-rwsr-Sr-T".to_string()),
            Just("crw-rw----".to_string()),
            Just("-rw-r--r--+".to_string()),
            Just("drwx".to_string()),
            Just("-éééééééééé".to_string()),
            "[-dlbcps][-rwxsStT]{0,12}",
        ],
        number(),
        proptest::collection::vec("[a-z0-9é]{1,8}", 0..3),
        number(),
        prop_oneof![
            Just("Jan".to_string()),
            Just("feb".to_string()),
            Just("Déc".to_string()),
            Just("Sept".to_string()),
            Just("May.".to_string()),
            "[A-Za-z]{3}"
        ],
        number(),
        prop_oneof![
            Just("12:34".to_string()),
            Just("2021".to_string()),
            Just("99:99".to_string()),
            Just("0".to_string()),
            Just("9999".to_string()),
            Just("10000".to_string()),
            Just(":".to_string()),
            number()
        ],
        nasty_name(),
    )
        .prop_map(|(perm, links, owners, size, mon, day, ty, name)| {
            format!("{perm} {links} {} {size} {mon} {day} {ty} {name}", owners.join(" "))
        })
}

fn dos_line() -> impl Strategy<Value = String> {
    (
        prop_oneof![
            Just("01-15-21".to_string()),
            Just("12/31/2019".to_string()),
            Just("13-32-99".to_string()),
            Just("1-1-9223372036854775807".to_string()),
            "[0-9]{1,4}[-/][0-9]{1,4}[-/][0-9]{1,19}"
        ],
        prop_oneof![
            Just("12:34PM".to_string()),
            Just("12:05am".to_string()),
            Just("17:45".to_string()),
            Just("99:99PM".to_string()),
            Just("9223372036854775807:1PM".to_string()),
            "[0-9]{1,3}:[0-9]{1,3}(AM|PM)?"
        ],
        prop_oneof![Just("<DIR>".to_string()), Just("<JUNCTION>".to_string()), Just("1,234,567".to_string()), number()],
        nasty_name(),
    )
        .prop_map(|(d, t, what, name)| format!("{d}  {t}  {what}  {name}"))
}

fn any_line() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => mlsx_line(),
        3 => unix_line(),
        2 => dos_line(),
        1 => any::<String>(),
        1 => proptest::collection::vec(any::<u8>(), 0..80).prop_map(|b| String::from_utf8_lossy(&b).into_owned()),
        1 => Just("total 12".to_string()),
    ]
}

/// The clock is ours, not the server's: any time between 1970 and 2100.
fn clock() -> impl Strategy<Value = i64> {
    prop_oneof![Just(NOW), Just(0i64), 0i64..4_102_444_800_000]
}

fn entry_is_harmless(dir: &VPath, it: Item) -> Result<(), TestCaseError> {
    let (name, kind) = (it.name.clone(), it.kind);
    let Some(e) = item_to_entry(dir, it) else { return Ok(()) };
    let n = e.path.name();
    prop_assert_eq!(n, name.as_str());
    prop_assert!(!n.is_empty() && n != "." && n != "..", "dot entry reported: {n:?}");
    prop_assert!(!n.contains('/') && !n.contains('\0'), "separator or NUL in a listed name: {n:?}");
    prop_assert!(e.path.parent().as_ref() == Some(dir), "{:?} is not directly inside {:?}", e.path, dir);
    prop_assert_eq!(e.path.depth(), dir.depth() + 1);
    prop_assert!(kind != ItemKind::Skip);
    if let Some(ms) = e.mtime_ms {
        // Years 1000 to 9999, give or take a leap second.
        prop_assert!((-30_610_224_000_000..=253_402_300_860_999).contains(&ms), "time out of range: {ms}");
    }
    Ok(())
}

fn line_case(line: &str, now_ms: i64) -> Result<(), TestCaseError> {
    let dirs = [VPath::root(), VPath::parse("pub/incoming").unwrap()];
    for item in [parse_mlsx(line), parse_unix_list(line, now_ms), parse_dos_list(line), parse_list_line(line, now_ms)]
        .into_iter()
        .flatten()
    {
        for d in &dirs {
            entry_is_harmless(d, item.clone())?;
        }
    }
    let _ = (parse_time_val(line), reply_value(line));
    Ok(())
}

fn time_case(text: &str, ms: i64) -> Result<(), TestCaseError> {
    if let Some(t) = parse_time_val(text) {
        // Accepted values survive formatting, to the second.
        prop_assert_eq!(parse_time_val(&format_time_val(t)), Some(t.div_euclid(1000) * 1000), "{}", text);
    }
    // Any time at all can be formatted (it comes from the other side of a transfer).
    let s = format_time_val(ms);
    prop_assert!(s.len() >= 14, "{s}");
    if (0..253_402_300_800_000).contains(&ms) {
        prop_assert_eq!(parse_time_val(&s), Some(ms / 1000 * 1000));
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(600))]

    #[test]
    fn listing_lines_never_panic_or_escape(line in any_line(), now in clock()) {
        line_case(&line, now)?;
    }

    #[test]
    fn times_never_panic(text in time_val(), ms in any::<i64>()) {
        time_case(&text, ms)?;
    }

    #[test]
    fn calendar_fields_out_of_range_are_refused(y in any::<i64>(), mo in -3i64..20, d in -3i64..40, h in -3i64..30, mi in -3i64..70, s in -3i64..70, ms in 0i64..1000) {
        if let Some(t) = civil_to_ms(y, mo, d, h, mi, s, ms) {
            prop_assert!((1000..=9999).contains(&y) && (1..=12).contains(&mo) && (1..=31).contains(&d));
            prop_assert!((-30_610_224_000_000..=253_402_300_860_999 + 3 * 86_400_000).contains(&t));
        }
    }

    #[test]
    fn feature_lists_never_panic(map in proptest::collection::hash_map(
        prop_oneof![Just("MLST".to_string()), Just("REST".to_string()), Just(" mlsd ".to_string()), "[A-Za-z8 ]{0,6}"],
        proptest::option::of(prop_oneof![Just("type*;size*;modify*;UNIX.mode;unique;".to_string()), Just("STREAM".to_string()), Just(";;*;**;".to_string()), any::<String>()]),
        0..6,
    )) {
        let map: HashMap<String, Option<String>> = map;
        let f = ServerFeatures::from_map(&map, &["MFMT"]);
        prop_assert!(!f.mfmt);
        if let Some(opts) = f.mlst_opts() {
            prop_assert!(f.mlsx && !opts.contains(['\r', '\n']));
        }
    }
}

/// The generators above do produce lines the parsers accept: without this the
/// properties could pass by rejecting everything.
#[test]
fn well_formed_lines_are_parsed() {
    let dir = VPath::parse("pub").unwrap();
    let e = item_to_entry(&dir, parse_mlsx("type=file;size=12;modify=20240101120000; a b.txt").unwrap()).unwrap();
    assert_eq!((e.path.as_str(), e.size), ("pub/a b.txt", 12));
    let e = item_to_entry(&dir, parse_unix_list("-rw-r--r-- 1 u g 7 Jan  2 03:04 x.bin", NOW).unwrap()).unwrap();
    assert_eq!((e.path.as_str(), e.size), ("pub/x.bin", 7));
    let e = item_to_entry(&dir, parse_dos_list("01-15-21  12:34PM  <DIR>  My Documents").unwrap()).unwrap();
    assert_eq!(e.path.as_str(), "pub/My Documents");
}

#[test]
fn hostile_names_are_dropped() {
    let dir = VPath::parse("pub").unwrap();
    for line in [
        "type=file;size=1; ../../etc/passwd",
        "type=file;size=1; /etc/passwd",
        "type=file;size=1; a/b",
        "type=dir; ..",
        "type=dir; .",
        "type=file;size=1; x\0y",
        "-rw-r--r-- 1 u g 7 Jan  2 03:04 ../../.ssh/authorized_keys",
        "-rw-r--r-- 1 u g 7 Jan  2 03:04 /etc/shadow",
        "lrwxrwxrwx 1 u g 7 Jan  2 03:04 ../x -> /etc/shadow",
        "drwxr-xr-x 2 u g 4096 Jan  1 00:00 ..",
        "01-15-21  12:34PM  <DIR>  ..",
        "01-15-21  12:34PM  12  sub/../../x.txt",
    ] {
        // MLSD answers go to one parser and LIST answers to the other, as in `list`.
        let item = if line.starts_with("type=") { parse_mlsx(line) } else { parse_list_line(line, NOW) };
        if let Some(it) = item {
            assert!(item_to_entry(&dir, it).is_none(), "{line:?} produced an entry");
        }
    }
    // A backslash is an ordinary character in an FTP name; it stays one component here
    // and the local disk backend refuses it on Windows.
    let it = parse_mlsx("type=file;size=1; ..\\..\\x").unwrap();
    assert_eq!(item_to_entry(&dir, it).unwrap().path.depth(), 2);
}

/// Long run: `cargo test -p ls-backend-ftp --lib fuzz -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    let run = |f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() }))
    };
    run(&|r| r.run(&(any_line(), clock()), |(l, now)| line_case(&l, now)).unwrap());
    run(&|r| r.run(&any_line(), |l| line_case(&l, NOW)).unwrap());
    run(&|r| r.run(&(time_val(), any::<i64>()), |(t, ms)| time_case(&t, ms)).unwrap());
}
