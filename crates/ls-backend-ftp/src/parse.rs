//! Pure parsers: FEAT results, MLSx facts, `LIST` lines (unix and DOS) and
//! FTP timestamps. Nothing here touches the network.

use std::collections::HashMap;

/// What kind of thing a listing line describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ItemKind {
    File,
    Dir,
    Symlink,
    /// `.` / `..` or MLSD `cdir` / `pdir`: never reported to callers.
    Skip,
}

/// One parsed listing line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Item {
    pub name: String,
    pub kind: ItemKind,
    pub size: u64,
    pub mtime_ms: Option<i64>,
    /// False when the time came from a `LIST` line: minute precision in an
    /// unknown time zone.
    pub mtime_exact: bool,
    pub unix_mode: Option<u32>,
    pub link_target: Option<String>,
    pub unique: Option<String>,
}

impl Item {
    fn new(name: String, kind: ItemKind) -> Self {
        Self {
            name,
            kind,
            size: 0,
            mtime_ms: None,
            mtime_exact: false,
            unix_mode: None,
            link_target: None,
            unique: None,
        }
    }
}

/// What the server offers, from `FEAT`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ServerFeatures {
    pub mlsx: bool,
    /// Facts the server sends without being asked (starred in FEAT), lower case.
    pub mlst_default_facts: Vec<String>,
    /// All facts the server knows, lower case.
    pub mlst_facts: Vec<String>,
    pub rest_stream: bool,
    pub mfmt: bool,
    pub mdtm: bool,
    pub size: bool,
    pub utf8: bool,
    pub epsv: bool,
}

impl ServerFeatures {
    /// Build from the feature map; names in `ignore` are treated as absent.
    pub fn from_map(map: &HashMap<String, Option<String>>, ignore: &[&str]) -> Self {
        let mut f = Self::default();
        for (name, value) in map {
            let name = name.trim().to_ascii_uppercase();
            if ignore.iter().any(|i| i.eq_ignore_ascii_case(&name)) {
                continue;
            }
            let value = value.as_deref().unwrap_or("").trim();
            match name.as_str() {
                "MLST" => {
                    f.mlsx = true;
                    for fact in value.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                        let lower = fact.trim_end_matches('*').to_ascii_lowercase();
                        if fact.ends_with('*') {
                            f.mlst_default_facts.push(lower.clone());
                        }
                        f.mlst_facts.push(lower);
                    }
                }
                "MLSD" => f.mlsx = true,
                "REST" => f.rest_stream = value.to_ascii_uppercase().split_whitespace().any(|v| v == "STREAM"),
                "MFMT" => f.mfmt = true,
                "MDTM" => f.mdtm = true,
                "SIZE" => f.size = true,
                "UTF8" => f.utf8 = true,
                "EPSV" => f.epsv = true,
                _ => {}
            }
        }
        f
    }

    /// `OPTS MLST` argument to send, if the facts we need are known to the
    /// server but not all sent by default.
    pub fn mlst_opts(&self) -> Option<String> {
        const WANT: [&str; 5] = ["type", "size", "modify", "unix.mode", "unique"];
        if !self.mlsx || self.mlst_facts.is_empty() {
            return None;
        }
        let need = |n: &str| self.mlst_facts.iter().any(|f| f == n) && !self.mlst_default_facts.iter().any(|f| f == n);
        if !["type", "size", "modify"].iter().any(|n| need(n)) {
            return None;
        }
        let mut s = String::new();
        for w in WANT {
            if self.mlst_facts.iter().any(|f| f == w) {
                s.push_str(w);
                s.push(';');
            }
        }
        Some(s)
    }
}

// --- time ---------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Milliseconds since the epoch for a UTC calendar time, if the fields are in range.
pub(crate) fn civil_to_ms(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, ms: i64) -> Option<i64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || !(0..24).contains(&h) || !(0..60).contains(&mi) {
        return None;
    }
    // 60 allows a leap second.
    if !(0..=60).contains(&s) || !(1000..=9999).contains(&y) {
        return None;
    }
    Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s) * 1000 + ms)
}

/// Parse `YYYYMMDDHHMMSS[.sss]` (RFC 3659 time-val, UTC).
pub(crate) fn parse_time_val(s: &str) -> Option<i64> {
    let s = s.trim();
    let (main, frac) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    if main.len() != 14 || !main.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |r: std::ops::Range<usize>| main[r].parse::<i64>().ok();
    let mut ms = 0i64;
    for (i, b) in frac.bytes().take(3).enumerate() {
        ms += i64::from(b - b'0') * [100, 10, 1][i];
    }
    civil_to_ms(n(0..4)?, n(4..6)?, n(6..8)?, n(8..10)?, n(10..12)?, n(12..14)?, ms)
}

/// Format milliseconds since the epoch as `YYYYMMDDHHMMSS` (UTC, whole
/// seconds: several servers reject fractions in `MFMT`).
pub(crate) fn format_time_val(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!("{y:04}{m:02}{d:02}{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Last whitespace-separated token of a reply such as `213 20240101120000`.
pub(crate) fn reply_value(body: &str) -> Option<&str> {
    body.lines().last()?.split_whitespace().last()
}

// --- MLSx ---------------------------------------------------------------------

/// Parse one MLSD line, or the fact line of an MLST reply:
/// `type=file;size=12;modify=20240101120000; name`.
pub(crate) fn parse_mlsx(line: &str) -> Option<Item> {
    let line = line.trim_end_matches(['\r', '\n']);
    let line = if line.starts_with(' ') && line[1..].contains('=') && !line[1..].starts_with(' ') {
        // MLST replies are indented by one space.
        &line[1..]
    } else {
        line
    };
    let (facts, name) = line.split_once(' ')?;
    if name.is_empty() {
        return None;
    }
    let mut it = Item::new(name.to_string(), ItemKind::File);
    for fact in facts.split(';').filter(|f| !f.is_empty()) {
        let Some((k, v)) = fact.split_once('=') else { continue };
        match k.to_ascii_lowercase().as_str() {
            "type" => {
                let lv = v.to_ascii_lowercase();
                it.kind = match lv.as_str() {
                    "file" => ItemKind::File,
                    "dir" => ItemKind::Dir,
                    "cdir" | "pdir" => ItemKind::Skip,
                    _ if lv.starts_with("os.unix=slink") || lv.starts_with("os.unix=symlink") => {
                        it.link_target = v.split_once(':').map(|(_, t)| t.to_string()).filter(|t| !t.is_empty());
                        ItemKind::Symlink
                    }
                    // Devices, sockets and the like: listed as plain files.
                    _ => ItemKind::File,
                };
            }
            "size" | "sizd" => it.size = v.parse().unwrap_or(0),
            "modify" => {
                it.mtime_ms = parse_time_val(v);
                it.mtime_exact = it.mtime_ms.is_some();
            }
            "unix.mode" => it.unix_mode = u32::from_str_radix(v, 8).ok(),
            "unique" => it.unique = Some(v.to_string()).filter(|u| !u.is_empty()),
            _ => {}
        }
    }
    if it.name == "." || it.name == ".." {
        it.kind = ItemKind::Skip;
    }
    if it.kind == ItemKind::Dir {
        it.size = 0;
    }
    Some(it)
}

// --- LIST -----------------------------------------------------------------------

fn month_number(s: &str) -> Option<i64> {
    const M: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let l = s.get(..3)?.to_ascii_lowercase();
    if s.len() > 4 {
        return None;
    }
    M.iter().position(|m| *m == l).map(|i| i as i64 + 1)
}

/// Split into whitespace-separated tokens, remembering where each ends.
fn tokens(line: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in line.char_indices() {
        if c == ' ' || c == '\t' {
            if let Some(s) = start.take() {
                out.push((s, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        out.push((s, line.len()));
    }
    out
}

/// The text after token `idx` of a DOS line. Columns are padded with blanks, so leading
/// blanks are not part of the name.
fn rest_after<'a>(line: &'a str, toks: &[(usize, usize)], idx: usize) -> Option<&'a str> {
    let rest = line.get(toks.get(idx)?.1..)?.trim_start_matches([' ', '\t']);
    if rest.is_empty() { None } else { Some(rest) }
}

/// Parse a unix-style `LIST` line. `now_ms` resolves dates that omit the year.
pub(crate) fn parse_unix_list(line: &str, now_ms: i64) -> Option<Item> {
    let line = line.trim_end_matches(['\r', '\n']);
    let first = line.bytes().next()?;
    let kind = match first {
        b'-' => ItemKind::File,
        b'd' => ItemKind::Dir,
        b'l' => ItemKind::Symlink,
        b'b' | b'c' | b'p' | b's' => ItemKind::File,
        _ => return None,
    };
    let toks = tokens(line);
    let tok = |i: usize| toks.get(i).map(|&(s, e)| &line[s..e]);
    if tok(0)?.len() < 10 {
        return None;
    }
    // Find "<size> <Mon> <day> <time|year>"; owner/group columns vary.
    let mi = (3..toks.len().saturating_sub(2)).find(|&i| {
        month_number(tok(i).unwrap_or("")).is_some()
            && tok(i + 1).is_some_and(|d| d.parse::<u8>().is_ok())
            && tok(i - 1).is_some_and(|s| s.parse::<u64>().is_ok())
    })?;
    let size: u64 = tok(mi - 1)?.parse().ok()?;
    let month = month_number(tok(mi)?)?;
    let day: i64 = tok(mi + 1)?.parse().ok()?;
    let ty = tok(mi + 2)?;
    let mtime_ms = if let Some((h, m)) = ty.split_once(':') {
        let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
        let (this_year, _, _) = civil_from_days(now_ms.div_euclid(86_400_000));
        // No year means "within the last six months or so": never in the future.
        civil_to_ms(this_year, month, day, h, m, 0, 0)
            .filter(|t| *t <= now_ms + 2 * 86_400_000)
            .or_else(|| civil_to_ms(this_year - 1, month, day, h, m, 0, 0))
    } else {
        civil_to_ms(ty.parse().ok()?, month, day, 0, 0, 0, 0)
    };
    // One blank separates the date from the name; any more belong to the name.
    let mut name = line.get(toks[mi + 2].1 + 1..).filter(|n| !n.is_empty())?.to_string();
    let mut it = Item::new(String::new(), kind);
    if kind == ItemKind::Symlink
        && let Some((n, target)) = name.split_once(" -> ")
    {
        it.link_target = Some(target.to_string());
        name = n.to_string();
    }
    it.unix_mode = unix_mode(tok(0)?);
    it.size = if kind == ItemKind::Dir { 0 } else { size };
    it.mtime_ms = mtime_ms;
    if name == "." || name == ".." {
        it.kind = ItemKind::Skip;
    }
    it.name = name;
    Some(it)
}

fn unix_mode(perms: &str) -> Option<u32> {
    let b = perms.as_bytes().get(1..10)?;
    let mut mode = 0u32;
    for (i, c) in b.iter().enumerate() {
        let bit = 1u32 << (8 - i);
        match c {
            b'-' => {}
            b'r' | b'w' | b'x' => mode |= bit,
            b's' | b't' => {
                mode |= bit;
                mode |= [0o4000, 0o2000, 0o1000][i / 3];
            }
            b'S' | b'T' => mode |= [0o4000, 0o2000, 0o1000][i / 3],
            _ => return None,
        }
    }
    Some(mode)
}

/// Parse a DOS/IIS-style `LIST` line: `01-15-21  12:34PM  <DIR>  name`.
pub(crate) fn parse_dos_list(line: &str) -> Option<Item> {
    let line = line.trim_end_matches(['\r', '\n']);
    let toks = tokens(line);
    let tok = |i: usize| toks.get(i).map(|&(s, e)| &line[s..e]);
    let date = tok(0)?;
    let mut dp = date.split(['-', '/']);
    let (mo, d, y): (i64, i64, i64) = (dp.next()?.parse().ok()?, dp.next()?.parse().ok()?, dp.next()?.parse().ok()?);
    if dp.next().is_some() || !date.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    let y = match y {
        0..=69 => 2000 + y,
        70..=99 => 1900 + y,
        _ => y,
    };
    let time = tok(1)?.to_ascii_uppercase();
    let (clock, half) = match time.strip_suffix("AM") {
        Some(c) => (c, Some(false)),
        None => match time.strip_suffix("PM") {
            Some(c) => (c, Some(true)),
            None => (time.as_str(), None),
        },
    };
    let (h, mi) = clock.split_once(':')?;
    let (mut h, mi): (i64, i64) = (h.parse().ok()?, mi.parse().ok()?);
    match half {
        Some(true) if h < 12 => h += 12,
        Some(false) if h == 12 => h = 0,
        _ => {}
    }
    let what = tok(2)?;
    let (kind, size) = if what.eq_ignore_ascii_case("<DIR>") {
        (ItemKind::Dir, 0)
    } else if what.starts_with('<') {
        // <JUNCTION>, <SYMLINKD>, ...
        (ItemKind::Symlink, 0)
    } else {
        (ItemKind::File, what.replace(',', "").parse().ok()?)
    };
    let name = rest_after(line, &toks, 2)?.to_string();
    let mut it = Item::new(name, kind);
    it.size = size;
    it.mtime_ms = civil_to_ms(y, mo, d, h, mi, 0, 0);
    if it.name == "." || it.name == ".." {
        it.kind = ItemKind::Skip;
    }
    Some(it)
}

/// Parse a `LIST` line of either style. `None` for lines that are not entries
/// (`total 12`, blank lines, banners).
pub(crate) fn parse_list_line(line: &str, now_ms: i64) -> Option<Item> {
    let t = line.trim();
    if t.is_empty() || t.to_ascii_lowercase().starts_with("total ") {
        return None;
    }
    parse_unix_list(line.trim_start(), now_ms).or_else(|| parse_dos_list(t))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2024-06-15 12:00:00 UTC
    const NOW: i64 = 1_718_452_800_000;

    #[test]
    fn time_val_round_trip() {
        assert_eq!(parse_time_val("19700101000000"), Some(0));
        assert_eq!(parse_time_val("20200913122640"), Some(1_600_000_000_000));
        assert_eq!(parse_time_val("20200913122640.123"), Some(1_600_000_000_123));
        assert_eq!(parse_time_val("20200913122640.5"), Some(1_600_000_000_500));
        assert_eq!(format_time_val(1_600_000_000_000), "20200913122640");
        assert_eq!(format_time_val(1_600_000_000_999), "20200913122640");
        assert_eq!(format_time_val(0), "19700101000000");
        assert_eq!(format_time_val(951_782_400_000), "20000229000000");
        for ms in [0i64, 86_399_000, 1_500_000_000_000, 1_709_164_800_000, 4_102_444_800_000] {
            assert_eq!(parse_time_val(&format_time_val(ms)), Some(ms));
        }
        assert_eq!(parse_time_val("2020091312464"), None);
        assert_eq!(parse_time_val("20201313124640"), None);
        assert_eq!(parse_time_val("garbage"), None);
    }

    #[test]
    fn reply_values() {
        assert_eq!(reply_value("213 20200913122640\r\n"), Some("20200913122640"));
        assert_eq!(reply_value("213 1234"), Some("1234"));
    }

    #[test]
    fn mlsx_lines() {
        let f =
            parse_mlsx("type=file;size=1234;modify=20200913122640;UNIX.mode=0644;unique=fd01g1a2; small file ünï.bin")
                .unwrap();
        assert_eq!(f.name, "small file ünï.bin");
        assert_eq!((f.kind, f.size, f.mtime_ms), (ItemKind::File, 1234, Some(1_600_000_000_000)));
        assert!(f.mtime_exact);
        assert_eq!(f.unix_mode, Some(0o644));
        assert_eq!(f.unique.as_deref(), Some("fd01g1a2"));

        let d = parse_mlsx("Type=dir;Modify=20200913122640.250;sizd=4096; sub").unwrap();
        assert_eq!((d.kind, d.size, d.mtime_ms), (ItemKind::Dir, 0, Some(1_600_000_000_250)));

        assert_eq!(parse_mlsx("type=cdir;modify=20200913122640; .").unwrap().kind, ItemKind::Skip);
        assert_eq!(parse_mlsx("type=pdir;modify=20200913122640; ..").unwrap().kind, ItemKind::Skip);
        assert_eq!(parse_mlsx("type=dir; ..").unwrap().kind, ItemKind::Skip);

        let l = parse_mlsx("type=OS.unix=slink:/data/target;size=7; link").unwrap();
        assert_eq!(l.kind, ItemKind::Symlink);
        assert_eq!(l.link_target.as_deref(), Some("/data/target"));

        // MLST reply line: leading space, full path as the name.
        let m = parse_mlsx(" type=file;size=5;modify=20200913122640; /conf/a b.txt").unwrap();
        assert_eq!((m.name.as_str(), m.size), ("/conf/a b.txt", 5));

        // No facts at all.
        assert_eq!(parse_mlsx(" bare name").unwrap().name, "bare name");
        assert!(parse_mlsx("nofactsnospace").is_none());
    }

    #[test]
    fn unix_list_lines() {
        let f =
            parse_unix_list("-rw-r--r--    1 ftp      ftp          1234 Jan 15 12:34 small file ünï.bin", NOW).unwrap();
        assert_eq!((f.name.as_str(), f.kind, f.size), ("small file ünï.bin", ItemKind::File, 1234));
        assert_eq!(f.mtime_ms, civil_to_ms(2024, 1, 15, 12, 34, 0, 0));
        assert!(!f.mtime_exact);
        assert_eq!(f.unix_mode, Some(0o644));

        let d = parse_unix_list("drwxr-xr-x   2 1000     1000         4096 Mar  3  2021 sub", NOW).unwrap();
        assert_eq!((d.name.as_str(), d.kind, d.size), ("sub", ItemKind::Dir, 0));
        assert_eq!(d.mtime_ms, civil_to_ms(2021, 3, 3, 0, 0, 0, 0));
        assert_eq!(d.unix_mode, Some(0o755));

        // A date later in the year than "now" belongs to last year.
        let old = parse_unix_list("-rw-r--r-- 1 u g 10 Nov 30 08:00 x", NOW).unwrap();
        assert_eq!(old.mtime_ms, civil_to_ms(2023, 11, 30, 8, 0, 0, 0));

        let l = parse_unix_list("lrwxrwxrwx   1 root     root            7 Feb  1 09:10 current -> v1.2", NOW).unwrap();
        assert_eq!((l.name.as_str(), l.kind), ("current", ItemKind::Symlink));
        assert_eq!(l.link_target.as_deref(), Some("v1.2"));

        // No group column, huge size, setgid + sticky bits.
        let g = parse_unix_list("-rwxr-sr-t 1 owner 5368709120 Dec 31 2019 big.iso", NOW).unwrap();
        assert_eq!((g.name.as_str(), g.size), ("big.iso", 5_368_709_120));
        assert_eq!(g.unix_mode, Some(0o3755));

        // A file whose name looks like a date column.
        let odd = parse_unix_list("-rw-r--r-- 1 u g 7 Jan  2 03:04 Jan 5 2020", NOW).unwrap();
        assert_eq!(odd.name, "Jan 5 2020");

        let lead =
            parse_list_line("-rw-r--r--    1 1000     1000            7 Jan  2 03:04   two blanks", NOW).unwrap();
        assert_eq!(lead.name, "  two blanks");

        assert_eq!(parse_unix_list("drwxr-xr-x 2 u g 4096 Jan  1 00:00 .", NOW).unwrap().kind, ItemKind::Skip);
        assert_eq!(parse_unix_list("drwxr-xr-x 2 u g 4096 Jan  1 00:00 ..", NOW).unwrap().kind, ItemKind::Skip);
        assert!(parse_unix_list("total 24", NOW).is_none());
        assert!(parse_unix_list("-rw-r--r-- 1 u g", NOW).is_none());
    }

    #[test]
    fn dos_list_lines() {
        let d = parse_dos_list("01-15-21  12:34PM       <DIR>          My Documents").unwrap();
        assert_eq!((d.name.as_str(), d.kind, d.size), ("My Documents", ItemKind::Dir, 0));
        assert_eq!(d.mtime_ms, civil_to_ms(2021, 1, 15, 12, 34, 0, 0));

        let f = parse_dos_list("12-31-2019  11:59PM           1234567 report final.docx").unwrap();
        assert_eq!((f.name.as_str(), f.kind, f.size), ("report final.docx", ItemKind::File, 1_234_567));
        assert_eq!(f.mtime_ms, civil_to_ms(2019, 12, 31, 23, 59, 0, 0));

        let am = parse_dos_list("07-04-99  12:05AM                    0 empty.txt").unwrap();
        assert_eq!(am.mtime_ms, civil_to_ms(1999, 7, 4, 0, 5, 0, 0));
        assert_eq!(am.size, 0);

        let h24 = parse_dos_list("03-09-24  17:45              2,048 with,comma.bin").unwrap();
        assert_eq!((h24.size, h24.name.as_str()), (2048, "with,comma.bin"));
        assert_eq!(h24.mtime_ms, civil_to_ms(2024, 3, 9, 17, 45, 0, 0));

        assert!(parse_dos_list("not a listing line").is_none());
        assert!(parse_dos_list("01-15-21  12:34PM").is_none());
    }

    #[test]
    fn either_style() {
        assert_eq!(parse_list_line("-rw-r--r-- 1 u g 5 Jan  1 2020 a", NOW).unwrap().name, "a");
        assert_eq!(parse_list_line("01-01-20  01:00AM  5 a", NOW).unwrap().name, "a");
        assert!(parse_list_line("total 0", NOW).is_none());
        assert!(parse_list_line("", NOW).is_none());
        assert!(parse_list_line("226 Transfer complete", NOW).is_none());
    }

    #[test]
    fn features() {
        let mut m = HashMap::new();
        m.insert("MLST".to_string(), Some("type*;size*;modify*;perm;unique;UNIX.mode;".to_string()));
        m.insert("REST".to_string(), Some("STREAM".to_string()));
        m.insert("MFMT".to_string(), None);
        m.insert("UTF8".to_string(), None);
        m.insert("EPSV".to_string(), None);
        m.insert("MDTM".to_string(), None);
        m.insert("SIZE".to_string(), None);
        let f = ServerFeatures::from_map(&m, &[]);
        assert!(f.mlsx && f.rest_stream && f.mfmt && f.utf8 && f.epsv && f.mdtm && f.size);
        assert_eq!(f.mlst_default_facts, ["type", "size", "modify"]);
        assert_eq!(f.mlst_opts(), None);

        let g = ServerFeatures::from_map(&m, &["mlst", "MLSD", "MFMT"]);
        assert!(!g.mlsx && !g.mfmt && g.rest_stream);

        m.insert("MLST".to_string(), Some("type*;size;modify;unique;".to_string()));
        m.insert("REST".to_string(), None);
        let h = ServerFeatures::from_map(&m, &[]);
        assert!(!h.rest_stream);
        assert_eq!(h.mlst_opts().as_deref(), Some("type;size;modify;unique;"));
        assert_eq!(ServerFeatures::from_map(&HashMap::new(), &[]), ServerFeatures::default());
    }
}
