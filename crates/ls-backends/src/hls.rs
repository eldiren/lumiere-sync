//! HLS playlists (XFER-9): unencrypted or standard AES-128 media playlists are
//! fetched in parallel and joined into one file. Anything DRM-protected is refused.

use ls_vfs::{Error, ErrorKind, Result};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub uri: Url,
    /// Explicit IV; `None` = the segment's media sequence number.
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub uri: Url,
    /// `(offset, length)` when the segment is part of a larger resource.
    pub range: Option<(u64, u64)>,
    pub key: Option<Key>,
    pub sequence: u64,
}

impl Segment {
    pub fn iv(&self) -> [u8; 16] {
        match self.key.as_ref().and_then(|k| k.iv) {
            Some(iv) => iv,
            None => {
                let mut iv = [0u8; 16];
                iv[8..].copy_from_slice(&self.sequence.to_be_bytes());
                iv
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Playlist {
    /// A list of quality variants, best first.
    Master(Vec<Url>),
    Media {
        segments: Vec<Segment>,
        /// Fragmented MP4 rather than MPEG-TS.
        fmp4: bool,
    },
}

fn refuse(msg: &str) -> Error {
    Error::new(ErrorKind::Unsupported, msg)
}

const DRM: &str = "This stream is DRM-protected and cannot be downloaded.";

/// Split `A=1,B="x,y",C=0x12` into pairs, respecting quotes.
fn attributes(s: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut rest = s;
    while !rest.is_empty() {
        let Some((k, tail)) = rest.split_once('=') else { break };
        let (v, next) = if let Some(q) = tail.strip_prefix('"') {
            match q.split_once('"') {
                Some((v, n)) => (v, n.trim_start_matches(',')),
                None => (q, ""),
            }
        } else {
            match tail.split_once(',') {
                Some((v, n)) => (v, n),
                None => (tail, ""),
            }
        };
        out.push((k.trim().to_ascii_uppercase(), v.trim().to_string()));
        rest = next;
    }
    out
}

fn attr<'a>(a: &'a [(String, String)], name: &str) -> Option<&'a str> {
    a.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn join(base: &Url, uri: &str) -> Result<Url> {
    let u = base.join(uri.trim()).map_err(|_| refuse("The playlist contains an address that cannot be read."))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(refuse("The playlist points outside the web and cannot be downloaded."));
    }
    Ok(u)
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let h = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    // Hex digits only: the slicing below counts bytes, and a sign is not a digit.
    if h.len() > 32 || h.is_empty() || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let padded = format!("{h:0>32}");
    let mut iv = [0u8; 16];
    for (i, b) in iv.iter_mut().enumerate() {
        *b = u8::from_str_radix(&padded[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

/// `len[@offset]`; without an offset the range follows the previous one.
/// A range that cannot be read, is empty or ends past what a 64-bit offset
/// can express is refused: fetching the whole file in its place would put
/// the wrong bytes into the video.
fn parse_byterange(s: &str, previous_end: u64) -> Result<(u64, u64)> {
    let read = || {
        let (len, off): (u64, u64) = match s.split_once('@') {
            Some((l, o)) => (l.trim().parse().ok()?, o.trim().parse().ok()?),
            None => (s.trim().parse().ok()?, previous_end),
        };
        off.checked_add(len).filter(|_| len > 0).map(|_| (off, len))
    };
    read().ok_or_else(|| refuse("The playlist has an unreadable byte range."))
}

fn key_from(a: &[(String, String)], base: &Url) -> Result<Option<Key>> {
    match attr(a, "METHOD").unwrap_or("NONE") {
        "NONE" => return Ok(None),
        "AES-128" => {}
        _ => return Err(refuse(DRM)),
    }
    if attr(a, "KEYFORMAT").is_some_and(|f| !f.eq_ignore_ascii_case("identity")) {
        return Err(refuse(DRM));
    }
    let uri = attr(a, "URI").ok_or_else(|| refuse("The playlist names no key for its encrypted parts."))?;
    // Keys served by a licence system use their own schemes (skd:, data: with a PSSH box, …).
    let uri = base.join(uri).ok().filter(|u| matches!(u.scheme(), "http" | "https")).ok_or_else(|| refuse(DRM))?;
    let iv = match attr(a, "IV") {
        Some(v) => Some(parse_iv(v).ok_or_else(|| refuse("The playlist has an unreadable encryption setting."))?),
        None => None,
    };
    Ok(Some(Key { uri, iv }))
}

pub fn parse(text: &str, base: &Url) -> Result<Playlist> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if !lines.next().is_some_and(|l| l.trim_start_matches('\u{feff}').starts_with("#EXTM3U")) {
        return Err(refuse("The link does not lead to a playlist that can be downloaded."));
    }
    let mut variants: Vec<(u64, Url)> = vec![];
    let mut pending_variant: Option<u64> = None;
    let mut segments = vec![];
    let mut key: Option<Key> = None;
    let mut sequence = 0u64;
    let mut range: Option<(u64, u64)> = None;
    let mut previous_end = 0u64;
    let mut ended = false;
    let mut fmp4 = false;
    let mut is_media = false;
    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let a = attributes(rest);
            pending_variant = Some(attr(&a, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0));
        } else if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            key_from(&attributes(rest), base)?;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            key = key_from(&attributes(rest), base)?;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = rest.trim().parse().unwrap_or(0);
            is_media = true;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = Some(parse_byterange(rest, previous_end)?);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attributes(rest);
            let uri = attr(&a, "URI").ok_or_else(|| refuse("The playlist is incomplete."))?;
            let r = attr(&a, "BYTERANGE").map(|b| parse_byterange(b, 0)).transpose()?;
            segments.push(Segment { uri: join(base, uri)?, range: r, key: key.clone(), sequence });
            fmp4 = true;
            is_media = true;
        } else if line.starts_with("#EXT-X-ENDLIST") {
            ended = true;
        } else if line.starts_with("#EXTINF") || line.starts_with("#EXT-X-TARGETDURATION") {
            is_media = true;
        } else if !line.starts_with('#') {
            if let Some(bw) = pending_variant.take() {
                variants.push((bw, join(base, line)?));
                continue;
            }
            let uri = join(base, line)?;
            if let Some((off, len)) = range {
                previous_end = off + len;
            } else {
                previous_end = 0;
            }
            segments.push(Segment { uri, range: range.take(), key: key.clone(), sequence });
            sequence = sequence.wrapping_add(1);
            is_media = true;
        }
    }
    if !variants.is_empty() && !is_media {
        // Highest quality first; the others are fallbacks.
        variants.sort_by_key(|v| std::cmp::Reverse(v.0));
        return Ok(Playlist::Master(variants.into_iter().map(|v| v.1).collect()));
    }
    if segments.is_empty() {
        return Err(refuse("The playlist is empty."));
    }
    if !ended {
        return Err(refuse("This is a live broadcast. Only finished recordings can be downloaded."));
    }
    Ok(Playlist::Media { segments, fmp4 })
}

/// AES-128-CBC with PKCS#7 padding, as HLS uses it for whole segments.
pub fn decrypt(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
    let bad = || Error::new(ErrorKind::Other, "a part of the stream could not be decrypted");
    if key.len() != 16 {
        return Err(Error::new(ErrorKind::Other, "the stream's key has the wrong length"));
    }
    let dec = cbc::Decryptor::<aes::Aes128>::new_from_slices(key, iv).map_err(|_| bad())?;
    dec.decrypt_padded_vec_mut::<Pkcs7>(data).map_err(|_| bad())
}

/// Whether a response is a playlist, judged by its type or its address.
pub fn looks_like_playlist(content_type: Option<&str>, url: &Url) -> bool {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    ct.contains("mpegurl") || url.path().to_ascii_lowercase().ends_with(".m3u8")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example.org/video/main.m3u8?t=1").unwrap()
    }

    #[test]
    fn master_playlist_picks_best_quality_first() {
        let p = parse(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow/index.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=5000000,CODECS=\"avc1.64001f,mp4a.40.2\"\nhigh/index.m3u8\n",
            &base(),
        )
        .unwrap();
        let Playlist::Master(v) = p else { panic!() };
        assert_eq!(v[0].as_str(), "https://cdn.example.org/video/high/index.m3u8");
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn media_playlist_with_keys_and_ranges() {
        let p = parse(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:7\n\
             #EXTINF:6,\na.ts\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x000102030405060708090a0b0c0d0e0f\n#EXTINF:6,\nb.ts\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example.org/k2\"\n#EXTINF:6,\nc.ts\n\
             #EXT-X-KEY:METHOD=NONE\n#EXT-X-BYTERANGE:100@50\n#EXTINF:6,\nd.ts\n#EXT-X-BYTERANGE:30\n#EXTINF:6,\nd.ts\n#EXT-X-ENDLIST\n",
            &base(),
        )
        .unwrap();
        let Playlist::Media { segments: s, fmp4 } = p else { panic!() };
        assert!(!fmp4);
        assert_eq!(s.len(), 5);
        assert!(s[0].key.is_none());
        assert_eq!(s[1].iv()[15], 0x0f);
        assert_eq!(s[1].key.as_ref().unwrap().uri.as_str(), "https://cdn.example.org/video/key.bin");
        // No IV given: the media sequence number.
        assert_eq!(s[2].sequence, 9);
        assert_eq!(s[2].iv(), [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
        assert_eq!(s[3].range, Some((50, 100)));
        assert_eq!(s[4].range, Some((150, 30)));
    }

    #[test]
    fn protected_and_live_streams_are_refused() {
        let b = base();
        for bad in [
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"skd://x\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:text/plain;base64,AAAA\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n",
        ] {
            let e = parse(bad, &b).unwrap_err();
            assert!(e.message.contains("DRM"), "{e}");
        }
        let live = parse("#EXTM3U\n#EXTINF:1,\na.ts\n", &b).unwrap_err();
        assert!(live.message.contains("live"), "{live}");
        assert!(parse("<html>", &b).is_err());
        assert!(parse("#EXTM3U\n#EXTINF:1,\nfile:///etc/passwd\n#EXT-X-ENDLIST\n", &b).is_err());
    }

    #[test]
    fn fragmented_mp4_keeps_its_header_first() {
        let p = parse(
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"700@0\"\n#EXTINF:4,\ns1.m4s\n#EXT-X-ENDLIST\n",
            &base(),
        )
        .unwrap();
        let Playlist::Media { segments, fmp4 } = p else { panic!() };
        assert!(fmp4);
        assert!(segments[0].uri.path().ends_with("init.mp4"));
        assert_eq!(segments[0].range, Some((0, 700)));
    }
}
