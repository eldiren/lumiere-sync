//! Fuzz-style tests for HLS playlists, which are written by the server (spec §12.2, XFER-9).
//!
//! Property tests with a playlist-shaped generator and with raw text.
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-backends --test fuzz_hls -- --ignored`

use ls_backends::hls::{self, Playlist};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use url::Url;

fn base() -> Url {
    Url::parse("https://cdn.example.org/video/main.m3u8?t=1").unwrap()
}

fn number() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0".to_string()),
        Just("1".to_string()),
        Just(u64::MAX.to_string()),
        Just((u64::MAX - 1).to_string()),
        Just("18446744073709551616".to_string()),
        Just((u64::MAX / 2 + 1).to_string()),
        Just("-1".to_string()),
        Just("1e9".to_string()),
        Just("".to_string()),
        (0u64..5_000_000).prop_map(|n| n.to_string()),
        any::<u64>().prop_map(|n| n.to_string()),
    ]
}

fn uri() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("seg.ts".to_string()),
        Just("../up/seg.ts".to_string()),
        Just("/abs/seg.ts?x=1".to_string()),
        Just("https://other.example/seg.ts".to_string()),
        Just("http://plain.example/seg.ts".to_string()),
        Just("//host.example/seg.ts".to_string()),
        Just("file:///etc/passwd".to_string()),
        Just("FILE:///C:/Windows/win.ini".to_string()),
        Just("data:text/plain;base64,AAAA".to_string()),
        Just("javascript:alert(1)".to_string()),
        Just("ftp://host/seg.ts".to_string()),
        Just("skd://license".to_string()),
        Just("\\\\server\\share\\seg.ts".to_string()),
        Just("C:\\seg.ts".to_string()),
        Just("http://[::1".to_string()),
        Just("https://".to_string()),
        Just("".to_string()),
        "[a-z0-9./:?#@%-]{0,20}",
        any::<String>().prop_map(|s| s.replace(['\n', '\r'], "")),
    ]
}

fn iv() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0x00000000000000000000000000000001".to_string()),
        Just("0X1".to_string()),
        Just("0x".to_string()),
        Just("0x+1".to_string()),
        Just("0xzz".to_string()),
        Just("0xéééééééééééééééé".to_string()),
        Just("0x€".to_string()),
        Just(format!("0x{}", "f".repeat(33))),
        "0x[0-9a-fA-F]{0,34}",
        "0x.{0,20}",
        any::<String>().prop_map(|s| s.replace(['\n', '\r'], "")),
    ]
}

fn key_line() -> impl Strategy<Value = String> {
    (
        prop_oneof![
            Just("NONE"),
            Just("AES-128"),
            Just("SAMPLE-AES"),
            Just("aes-128"),
            Just(""),
            Just("AES-128,KEYFORMAT=\"com.apple.streamingkeydelivery\"")
        ],
        uri(),
        proptest::option::of(iv()),
        any::<bool>(),
    )
        .prop_map(|(m, u, iv, quote)| {
            let mut s = format!("#EXT-X-KEY:METHOD={m}");
            if quote {
                s.push_str(&format!(",URI=\"{u}\""));
            } else {
                s.push_str(&format!(",URI={u}"));
            }
            if let Some(iv) = iv {
                s.push_str(&format!(",IV={iv}"));
            }
            s
        })
}

fn line() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => uri(),
        2 => Just("#EXTINF:4.0,".to_string()),
        1 => Just("#EXT-X-ENDLIST".to_string()),
        1 => Just("#EXT-X-TARGETDURATION:4".to_string()),
        2 => number().prop_map(|n| format!("#EXT-X-MEDIA-SEQUENCE:{n}")),
        3 => (number(), proptest::option::of(number())).prop_map(|(l, o)| match o {
            Some(o) => format!("#EXT-X-BYTERANGE:{l}@{o}"),
            None => format!("#EXT-X-BYTERANGE:{l}"),
        }),
        2 => key_line(),
        1 => key_line().prop_map(|k| k.replace("#EXT-X-KEY", "#EXT-X-SESSION-KEY")),
        2 => (uri(), proptest::option::of((number(), number()))).prop_map(|(u, r)| match r {
            Some((l, o)) => format!("#EXT-X-MAP:URI=\"{u}\",BYTERANGE=\"{l}@{o}\""),
            None => format!("#EXT-X-MAP:URI=\"{u}\""),
        }),
        2 => number().prop_map(|n| format!("#EXT-X-STREAM-INF:BANDWIDTH={n},CODECS=\"a,b\"")),
        1 => Just("#EXT-X-STREAM-INF:".to_string()),
        1 => "#EXT-X-[A-Z-]{0,12}:[ -~]{0,30}",
        1 => any::<String>().prop_map(|s| s.replace(['\n', '\r'], "")),
        1 => Just("".to_string()),
    ]
}

fn playlist() -> impl Strategy<Value = String> {
    (
        prop_oneof![8 => Just("#EXTM3U"), 1 => Just("\u{feff}#EXTM3U"), 1 => Just("#EXTM3U8 junk"), 1 => Just("")],
        proptest::collection::vec(line(), 0..25),
        prop_oneof![Just("\n"), Just("\r\n")],
        any::<bool>(),
    )
        .prop_map(|(head, lines, nl, end)| {
            let mut s = format!("{head}{nl}{}", lines.join(nl));
            if end {
                s.push_str(nl);
                s.push_str("#EXT-X-ENDLIST");
            }
            s
        })
}

fn web(u: &Url) -> Result<(), TestCaseError> {
    prop_assert!(matches!(u.scheme(), "http" | "https"), "a playlist led to a non-web address: {u}");
    prop_assert!(u.host_str().is_some_and(|h| !h.is_empty()), "an address without a host: {u}");
    Ok(())
}

fn parse_case(text: &str) -> Result<(), TestCaseError> {
    // Whatever the text, parsing returns: it never panics.
    match hls::parse(text, &base()) {
        Err(e) => prop_assert!(!e.message.is_empty()),
        Ok(Playlist::Master(variants)) => {
            prop_assert!(!variants.is_empty());
            for v in &variants {
                web(v)?;
            }
        }
        Ok(Playlist::Media { segments, .. }) => {
            prop_assert!(!segments.is_empty());
            for s in &segments {
                web(&s.uri)?;
                if let Some(k) = &s.key {
                    web(&k.uri)?;
                }
                if let Some((off, len)) = s.range {
                    prop_assert!(len > 0, "an empty byte range was accepted");
                    prop_assert!(off.checked_add(len).is_some(), "byte range {off}+{len} overflows");
                }
                let _ = s.iv();
            }
        }
    }
    Ok(())
}

fn decrypt_case(key: &[u8], iv: [u8; 16], data: &[u8]) -> Result<(), TestCaseError> {
    match hls::decrypt(key, &iv, data) {
        Ok(plain) => {
            prop_assert_eq!(key.len(), 16);
            prop_assert!(!data.is_empty() && data.len().is_multiple_of(16));
            prop_assert!(plain.len() < data.len(), "padding must remove at least one byte");
        }
        Err(e) => prop_assert!(!e.message.is_empty()),
    }
    Ok(())
}

fn encrypt(key: &[u8; 16], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    cbc::Encryptor::<aes::Aes128>::new_from_slices(key, iv).unwrap().encrypt_padded_vec_mut::<Pkcs7>(plain)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn playlists_never_panic_or_leave_the_web(text in playlist()) {
        parse_case(&text)?;
    }

    #[test]
    fn raw_text_never_panics(text in any::<String>(), with_header in any::<bool>()) {
        let text = if with_header { format!("#EXTM3U\n{text}") } else { text };
        parse_case(&text)?;
    }

    #[test]
    fn raw_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..400)) {
        // The downloader decodes the body lossily, exactly like this.
        parse_case(&format!("#EXTM3U\n{}", String::from_utf8_lossy(&bytes)))?;
        let _ = hls::looks_like_playlist(Some(&String::from_utf8_lossy(&bytes)), &base());
    }

    #[test]
    fn decrypt_never_panics(
        key in prop_oneof![proptest::collection::vec(any::<u8>(), 16), proptest::collection::vec(any::<u8>(), 0..40)],
        iv in any::<[u8; 16]>(),
        data in prop_oneof![
            proptest::collection::vec(any::<u8>(), 0..100),
            (0usize..6).prop_flat_map(|blocks| proptest::collection::vec(any::<u8>(), blocks * 16)),
        ],
    ) {
        decrypt_case(&key, iv, &data)?;
    }

    #[test]
    fn decrypt_undoes_standard_encryption(key in any::<[u8; 16]>(), iv in any::<[u8; 16]>(), plain in proptest::collection::vec(any::<u8>(), 0..200)) {
        let sealed = encrypt(&key, &iv, &plain);
        prop_assert_eq!(hls::decrypt(&key, &iv, &sealed).unwrap(), plain);
    }
}

fn media(body: &str) -> ls_vfs::Result<Playlist> {
    hls::parse(&format!("#EXTM3U\n{body}\n#EXT-X-ENDLIST\n"), &base())
}

/// Failing input found by `playlists_never_panic_or_leave_the_web`:
/// `previous_end = off + len` overflowed.
#[test]
fn regression_byte_range_arithmetic_does_not_overflow() {
    for body in [
        format!("#EXT-X-BYTERANGE:{}@{}\nseg.ts", u64::MAX, 1),
        format!("#EXT-X-BYTERANGE:2@{}\nseg.ts", u64::MAX - 1),
        format!("#EXT-X-BYTERANGE:{0}@{0}\nseg.ts", u64::MAX),
        format!("#EXT-X-BYTERANGE:{}@0\na.ts\n#EXT-X-BYTERANGE:1\nb.ts", u64::MAX),
        format!("#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"{}@9\"\nseg.m4s", u64::MAX),
    ] {
        let e = media(&body).expect_err("an overflowing byte range must be refused");
        assert!(e.message.contains("byte range"), "{}", e.message);
    }
    // The largest range that still fits is fine.
    let ok = media(&format!("#EXT-X-BYTERANGE:1@{}\nseg.ts", u64::MAX - 1)).unwrap();
    let Playlist::Media { segments, .. } = ok else { panic!() };
    assert_eq!(segments[0].range, Some((u64::MAX - 1, 1)));
    // A range of no bytes names nothing.
    assert!(media("#EXT-X-BYTERANGE:0@5\nseg.ts").is_err());
}

/// Failing input: a media sequence at the top of the range, then one more segment.
#[test]
fn regression_media_sequence_does_not_overflow() {
    let p = media(&format!("#EXT-X-MEDIA-SEQUENCE:{}\na.ts\nb.ts\nc.ts", u64::MAX)).unwrap();
    let Playlist::Media { segments, .. } = p else { panic!() };
    assert_eq!(segments.len(), 3);
    assert_eq!(segments[0].sequence, u64::MAX);
}

/// Failing input: an IV with characters that are longer than one byte.
#[test]
fn regression_iv_with_multibyte_characters() {
    for iv in ["0xéééééééééééééééé", "0x€", "0x1€1", "0x\u{10000}\u{10000}"] {
        let r = media(&format!("#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\",IV={iv}\nseg.ts"));
        assert!(r.is_err(), "IV {iv:?} is not hexadecimal");
    }
    for iv in ["0x+1", "0x-1", "0x 1"] {
        assert!(media(&format!("#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\",IV={iv}\nseg.ts")).is_err(), "{iv:?}");
    }
    let ok = media("#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\",IV=0x0A\nseg.ts").unwrap();
    let Playlist::Media { segments, .. } = ok else { panic!() };
    assert_eq!(segments[0].iv()[15], 10);
}

#[test]
fn addresses_outside_the_web_are_refused() {
    for u in ["file:///etc/passwd", "data:text/plain,x", "javascript:alert(1)", "ftp://h/x.ts", "FILE:///c:/x"] {
        assert!(media(u).is_err(), "segment {u}");
        assert!(media(&format!("#EXT-X-MAP:URI=\"{u}\"\nseg.ts")).is_err(), "map {u}");
        assert!(media(&format!("#EXT-X-KEY:METHOD=AES-128,URI=\"{u}\"\nseg.ts")).is_err(), "key {u}");
        let master = hls::parse(&format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n{u}\n"), &base());
        assert!(master.is_err(), "variant {u}");
    }
}

/// Long run: `cargo test -p ls-backends --test fuzz_hls -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    let run = |f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() }))
    };
    run(&|r| r.run(&playlist(), |t| parse_case(&t)).unwrap());
    run(&|r| r.run(&any::<String>(), |t| parse_case(&format!("#EXTM3U\n{t}"))).unwrap());
    run(&|r| {
        r.run(
            &(
                proptest::collection::vec(any::<u8>(), 0..40),
                any::<[u8; 16]>(),
                proptest::collection::vec(any::<u8>(), 0..100),
            ),
            |(k, iv, d)| decrypt_case(&k, iv, &d),
        )
        .unwrap()
    });
}
