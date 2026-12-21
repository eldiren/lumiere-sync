//! XFER-9: an encrypted playlist is fetched in parts and joined.

use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use axum::{Router, http::header, routing::get};
use futures::StreamExt;
use ls_backends::{HttpBackend, HttpOptions};
use ls_vfs::{Backend, ErrorKind, VPath, VersionPin};

const KEY: [u8; 16] = *b"0123456789abcdef";

fn part(i: u64) -> Vec<u8> {
    (0..50_000u32).map(|n| (n as u64 * 31 + i * 7) as u8).collect()
}

fn encrypt(i: u64, iv: Option<[u8; 16]>) -> Vec<u8> {
    let iv = iv.unwrap_or_else(|| {
        let mut v = [0u8; 16];
        v[8..].copy_from_slice(&i.to_be_bytes());
        v
    });
    cbc::Encryptor::<aes::Aes128>::new_from_slices(&KEY, &iv).unwrap().encrypt_padded_vec_mut::<Pkcs7>(&part(i))
}

async fn serve() -> String {
    let playlist =
        |body: &'static str| move || async move { ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body) };
    let app = Router::new()
        .route(
            "/show/master.m3u8",
            get(playlist(
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900\nhigh/index.m3u8\n",
            )),
        )
        .route(
            "/show/high/index.m3u8",
            get(playlist(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:3\n#EXTINF:4,\nclear.ts\n\
                 #EXT-X-KEY:METHOD=AES-128,URI=\"../key\"\n#EXTINF:4,\nseg4.ts\n#EXTINF:4,\nseg5.ts\n\
                 #EXT-X-KEY:METHOD=AES-128,URI=\"../key\",IV=0x0000000000000000000000000000002a\n#EXTINF:4,\nseg6.ts\n#EXT-X-ENDLIST\n",
            )),
        )
        .route("/show/low/index.m3u8", get(playlist("#EXTM3U\n#EXTINF:4,\nnope.ts\n#EXT-X-ENDLIST\n")))
        .route("/show/key", get(|| async { KEY.to_vec() }))
        .route("/show/high/clear.ts", get(|| async { part(3) }))
        .route("/show/high/seg4.ts", get(|| async { encrypt(4, None) }))
        .route("/show/high/seg5.ts", get(|| async { encrypt(5, None) }))
        .route(
            "/show/high/seg6.ts",
            get(|| async {
                let mut iv = [0u8; 16];
                iv[15] = 0x2a;
                encrypt(6, Some(iv))
            }),
        )
        .route(
            "/drm.m3u8",
            get(playlist("#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n")),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn encrypted_stream_is_joined_into_one_file() {
    let base = serve().await;
    let b = HttpBackend::new(&format!("{base}/show/master.m3u8"), HttpOptions::default()).unwrap();
    let e = b.stat(&VPath::root()).await.unwrap();
    assert_eq!(b.suggested_name(), "video.ts");
    assert!(!b.capabilities().range_read);
    assert_eq!(e.content_type.as_deref(), Some("video/mp2t"));
    let mut s = b.read_range(&VPath::root(), 0..u64::MAX, &VersionPin::default()).await.unwrap();
    let mut got = Vec::new();
    while let Some(c) = s.next().await {
        got.extend_from_slice(&c.unwrap());
    }
    let want: Vec<u8> = (3..=6).flat_map(part).collect();
    assert_eq!(got.len(), want.len());
    assert!(got == want, "joined stream differs from the original parts");
    // It cannot be continued from the middle.
    assert!(b.read_range(&VPath::root(), 10..u64::MAX, &VersionPin::default()).await.is_err());
}

#[tokio::test]
async fn protected_stream_is_refused_with_a_plain_message() {
    let base = serve().await;
    let b = HttpBackend::new(&format!("{base}/drm.m3u8"), HttpOptions::default()).unwrap();
    let e = b.stat(&VPath::root()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unsupported);
    assert!(e.message.contains("DRM-protected"), "{e}");
}
