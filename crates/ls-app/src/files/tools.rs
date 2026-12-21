//! The parts of the file tools that need no window: the quick filter, the
//! rules of batch rename, the comparison of the two panes, what can be
//! previewed, and the saved tabs (UI-1, UI-4, UI-5).

use super::model::{Row, check_name_at};
use ls_config::Paths;
use ls_engine::Location;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Quick filter
// ---------------------------------------------------------------------------

/// What is typed into the filter of a pane. Without `*` or `?` it matches
/// names that contain the text; with them it must match the whole name.
/// Upper and lower case are the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameFilter {
    pattern: Vec<char>,
    glob: bool,
}

impl NameFilter {
    /// `None` when nothing is typed.
    pub fn new(text: &str) -> Option<Self> {
        let t = text.trim().to_lowercase();
        if t.is_empty() {
            return None;
        }
        let glob = t.contains(['*', '?']);
        Some(Self { pattern: t.chars().collect(), glob })
    }

    /// `name` must already be lower case.
    pub fn matches_lower(&self, name: &str) -> bool {
        if self.glob {
            let text: Vec<char> = name.chars().collect();
            glob_match(&self.pattern, &text)
        } else {
            let needle: String = self.pattern.iter().collect();
            name.contains(&needle)
        }
    }

    pub fn matches(&self, name: &str) -> bool {
        self.matches_lower(&name.to_lowercase())
    }
}

/// `*` is any run of characters, `?` is exactly one. No backtracking blow-up:
/// only the last `*` is retried.
fn glob_match(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

// ---------------------------------------------------------------------------
// Batch rename
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseChange {
    Lower,
    Upper,
    /// First letter of every word.
    Title,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameRule {
    /// `{name}` is the old name without its ending, `{ext}` the ending,
    /// `{n}` a counter and `{n:3}` the counter with at least three digits.
    Pattern {
        pattern: String,
        start: u64,
    },
    Replace {
        find: String,
        with: String,
    },
    /// The ending keeps its case.
    Case(CaseChange),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameRow {
    pub old: String,
    pub new: String,
    /// Why this row stops the whole rename, if it does.
    pub problem: Option<String>,
}

impl RenameRow {
    pub fn changes(&self) -> bool {
        self.old != self.new
    }
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext),
        _ => (name, ""),
    }
}

fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = true;
    for c in text.chars() {
        if c.is_alphanumeric() {
            if start {
                out.extend(c.to_uppercase());
            } else {
                out.extend(c.to_lowercase());
            }
            start = false;
        } else {
            out.push(c);
            start = true;
        }
    }
    out
}

/// Fill a pattern for one name. `Err` says what is wrong with the pattern itself.
fn fill_pattern(pattern: &str, name: &str, n: u64) -> Result<String, String> {
    let (stem, ext) = split_ext(name);
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else {
            return Err("A “{” in the pattern has no “}”.".into());
        };
        let token = &rest[open + 1..open + close];
        match token {
            "name" => out.push_str(stem),
            "ext" => out.push_str(ext),
            "n" => out.push_str(&n.to_string()),
            t if t.starts_with("n:") => {
                let width: usize = t[2..]
                    .parse()
                    .ok()
                    .filter(|w| (1..=12).contains(w))
                    .ok_or_else(|| format!("“{{{t}}}” needs a number of digits from 1 to 12, as in {{n:3}}."))?;
                out.push_str(&format!("{n:0width$}"));
            }
            t => return Err(format!("“{{{t}}}” is not known. Use {{name}}, {{ext}}, {{n}} or {{n:3}}.")),
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    // A name without an ending leaves "x." behind for "x.{ext}".
    if ext.is_empty() && out.ends_with('.') {
        out.pop();
    }
    Ok(out)
}

fn apply_rule(rule: &RenameRule, name: &str, position: u64) -> Result<String, String> {
    match rule {
        RenameRule::Pattern { pattern, start } => {
            if pattern.trim().is_empty() {
                return Err("Type a pattern, for example “Holiday {n:3}.{ext}”.".into());
            }
            fill_pattern(pattern, name, start + position)
        }
        RenameRule::Replace { find, with } => {
            if find.is_empty() {
                return Err("Type the text to find.".into());
            }
            Ok(name.replace(find.as_str(), with))
        }
        RenameRule::Case(change) => {
            let (stem, ext) = split_ext(name);
            let stem = match change {
                CaseChange::Lower => stem.to_lowercase(),
                CaseChange::Upper => stem.to_uppercase(),
                CaseChange::Title => title_case(stem),
            };
            Ok(if ext.is_empty() { stem } else { format!("{stem}.{ext}") })
        }
    }
}

/// The new name of every selected item, with what stops the rename (UI-5).
/// `selected` in the order shown; `others` are the other names in the folder.
/// Names that differ only in case count as the same, because many storages treat them so.
#[cfg(test)]
pub fn plan_rename(selected: &[String], others: &[String], rule: &RenameRule) -> Vec<RenameRow> {
    plan_rename_at(selected, others, rule, false)
}

/// [`plan_rename`] for a place whose names follow the rules of Windows (`windows`) or not.
pub fn plan_rename_at(selected: &[String], others: &[String], rule: &RenameRule, windows: bool) -> Vec<RenameRow> {
    let mut rows: Vec<RenameRow> = selected
        .iter()
        .enumerate()
        .map(|(i, old)| match apply_rule(rule, old, i as u64) {
            Ok(new) => match check_name_at(&new, windows) {
                Ok(checked) => RenameRow { old: old.clone(), new: checked, problem: None },
                Err(e) => RenameRow { old: old.clone(), new, problem: Some(e) },
            },
            Err(e) => RenameRow { old: old.clone(), new: old.clone(), problem: Some(e) },
        })
        .collect();
    let mut wanted: HashMap<String, usize> = HashMap::new();
    for row in &rows {
        *wanted.entry(row.new.to_lowercase()).or_default() += 1;
    }
    let taken: std::collections::HashSet<String> = others.iter().map(|n| n.to_lowercase()).collect();
    let being_renamed: std::collections::HashSet<String> = selected.iter().map(|n| n.to_lowercase()).collect();
    for row in &mut rows {
        if row.problem.is_some() || !row.changes() {
            continue;
        }
        let key = row.new.to_lowercase();
        if wanted[&key] > 1 {
            row.problem = Some(format!("Two or more items would be called “{}”.", row.new));
        } else if taken.contains(&key) {
            row.problem = Some(format!("“{}” already exists in this folder.", row.new));
        } else if key != row.old.to_lowercase() && being_renamed.contains(&key) {
            // The name is free only after another rename of this batch; the order would matter.
            row.problem = Some(format!("“{}” is the old name of another selected item. Rename in two steps.", row.new));
        } else if key == row.old.to_lowercase() {
            row.problem = Some("Only the case would change. Many storages treat that as the same name.".into());
        }
    }
    rows
}

/// `(how many names change, how many rows have a problem)`.
pub fn rename_counts(rows: &[RenameRow]) -> (usize, usize) {
    (
        rows.iter().filter(|r| r.changes() && r.problem.is_none()).count(),
        rows.iter().filter(|r| r.problem.is_some()).count(),
    )
}

/// What the dialog says under the preview.
pub fn rename_verdict(rows: &[RenameRow]) -> (bool, String) {
    let (changes, problems) = rename_counts(rows);
    if problems > 0 {
        (
            false,
            format!(
                "{problems} of {} cannot be renamed like this. Nothing is renamed until every row is fine.",
                rows.len()
            ),
        )
    } else if changes == 0 {
        (false, "No name would change.".to_string())
    } else if changes == rows.len() {
        (true, format!("{} will be renamed.", crate::format::items(changes)))
    } else {
        (true, format!("{} will be renamed; {} keep their names.", crate::format::items(changes), rows.len() - changes))
    }
}

// ---------------------------------------------------------------------------
// Comparing the two panes
// ---------------------------------------------------------------------------

/// What the other pane has under a name: `(size, modified, is a folder)`.
pub type OtherSide = HashMap<String, (u64, Option<i64>, bool)>;

pub fn other_side<'a>(rows: impl Iterator<Item = &'a Row>) -> OtherSide {
    rows.map(|r| (r.name.to_lowercase(), (r.size, r.mtime_ms, r.is_dir()))).collect()
}

/// How a row differs from the item of the same name in the other pane (UI-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    OnlyHere,
    Newer,
    Older,
    SizeDiffers,
    /// A file here, a folder there (or the other way round).
    KindDiffers,
}

impl Mark {
    /// The words shown in the row; the colour is extra.
    pub fn label(self) -> &'static str {
        match self {
            Mark::OnlyHere => "only here",
            Mark::Newer => "newer here",
            Mark::Older => "older here",
            Mark::SizeDiffers => "size differs",
            Mark::KindDiffers => "file on one side, folder on the other",
        }
    }
}

/// Times closer than this are the same: FAT and some servers keep two-second steps.
const SAME_TIME_MS: i64 = 2000;

pub fn compare_mark(row: &Row, other: &OtherSide) -> Option<Mark> {
    let Some(&(size, mtime, is_dir)) = other.get(&row.name.to_lowercase()) else {
        return Some(Mark::OnlyHere);
    };
    if is_dir != row.is_dir() {
        return Some(Mark::KindDiffers);
    }
    if row.is_dir() {
        return None;
    }
    match (row.mtime_ms, mtime) {
        (Some(here), Some(there)) if here - there > SAME_TIME_MS => Some(Mark::Newer),
        (Some(here), Some(there)) if there - here > SAME_TIME_MS => Some(Mark::Older),
        _ if size != row.size => Some(Mark::SizeDiffers),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Quick preview
// ---------------------------------------------------------------------------

/// The most text that is fetched for a preview; longer files show their beginning.
pub const TEXT_PREVIEW_BYTES: u64 = 256 * 1024;
/// Pictures larger than this are not fetched.
pub const IMAGE_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureKind {
    Png,
    Jpeg,
    Gif,
    Webp,
    Bmp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewPlan {
    /// Fetch the whole picture.
    Picture(PictureKind),
    /// Fetch this many bytes from the start and show them if they are text.
    Text { bytes: u64, whole: bool },
    /// Say this instead of fetching anything.
    No(String),
}

pub fn preview_plan(name: &str, size: u64, is_dir: bool) -> PreviewPlan {
    if is_dir {
        return PreviewPlan::No("A folder has no preview. Press Enter to open it.".into());
    }
    let ext = split_ext(name).1.to_ascii_lowercase();
    let picture = match ext.as_str() {
        "png" => Some(PictureKind::Png),
        "jpg" | "jpeg" => Some(PictureKind::Jpeg),
        "gif" => Some(PictureKind::Gif),
        "webp" => Some(PictureKind::Webp),
        "bmp" => Some(PictureKind::Bmp),
        _ => None,
    };
    match picture {
        Some(_) if size > IMAGE_PREVIEW_BYTES => PreviewPlan::No(format!(
            "Too large to preview: this picture is {}, and pictures are previewed up to {}.",
            crate::format::human(size),
            crate::format::human(IMAGE_PREVIEW_BYTES)
        )),
        Some(kind) => PreviewPlan::Picture(kind),
        None if size == 0 => PreviewPlan::No("The file is empty.".into()),
        None => PreviewPlan::Text { bytes: size.min(TEXT_PREVIEW_BYTES), whole: size <= TEXT_PREVIEW_BYTES },
    }
}

/// The fetched start of a file as text, or `None` when it is not text.
pub fn as_text(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    // A cut in the middle of a character at the end is fine; many broken ones are not text.
    let broken = text.chars().filter(|c| *c == char::REPLACEMENT_CHARACTER).count();
    (broken * 20 <= text.chars().count().max(20)).then(|| text.into_owned())
}

// ---------------------------------------------------------------------------
// Saved tabs
// ---------------------------------------------------------------------------

/// The tabs of one pane as they are kept between runs.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SavedSide {
    pub tabs: Vec<Location>,
    pub active: usize,
}

/// The app's own state file for the Files page: which folders are open in which tab.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SavedTabs {
    pub left: SavedSide,
    pub right: SavedSide,
}

/// The most tabs one pane restores or opens.
pub const MAX_TABS: usize = 12;

pub fn tabs_file(paths: &Paths) -> std::path::PathBuf {
    paths.state_dir.join("file-tabs.json")
}

impl SavedTabs {
    /// What was saved, or nothing when there is no file or it cannot be read.
    pub fn load(paths: &Paths) -> Self {
        let mut saved: Self = std::fs::read(tabs_file(paths))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        for side in [&mut saved.left, &mut saved.right] {
            side.tabs.truncate(MAX_TABS);
            side.active = side.active.min(side.tabs.len().saturating_sub(1));
        }
        saved
    }

    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        std::fs::create_dir_all(&paths.state_dir)?;
        let text = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        // Written beside the file and moved over it, so a crash leaves the old one whole.
        let temporary = tabs_file(paths).with_extension("json.new");
        std::fs::write(&temporary, text)?;
        std::fs::rename(temporary, tabs_file(paths))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_rename_names_the_rows_windows_would_refuse() {
        let rule = RenameRule::Replace { find: "draft".into(), with: "con".into() };
        let selected = names(&["draft.txt", "draft notes.txt"]);
        // On a remote these are ordinary names.
        assert!(plan_rename_at(&selected, &[], &rule, false).iter().all(|r| r.problem.is_none()));
        // On this computer under Windows the first would be the device CON.
        let rows = plan_rename_at(&selected, &[], &rule, true);
        assert_eq!(rows[0].new, "con.txt");
        assert!(rows[0].problem.as_deref().is_some_and(|p| p.contains("Windows keeps the name CON")), "{rows:?}");
        assert_eq!((rows[1].new.as_str(), &rows[1].problem), ("con notes.txt", &None));
        let dot = RenameRule::Replace { find: "a".into(), with: "b.".into() };
        let rows = plan_rename_at(&names(&["a"]), &[], &dot, true);
        assert!(rows[0].problem.as_deref().is_some_and(|p| p.contains("cannot end with a dot")), "{rows:?}");
    }
    use ls_vfs::{EntryKind, VPath};

    #[test]
    fn the_filter_matches_text_anywhere_or_a_whole_glob() {
        assert_eq!(NameFilter::new("   "), None);
        let plain = NameFilter::new("Reel").unwrap();
        assert!(plain.matches("final REEL 2.mov") && !plain.matches("take.mov"));
        let glob = NameFilter::new("*.MOV").unwrap();
        assert!(glob.matches("a.mov") && glob.matches(".mov") && !glob.matches("a.mov.txt"));
        let one = NameFilter::new("take?.mov").unwrap();
        assert!(one.matches("take1.mov") && !one.matches("take12.mov") && !one.matches("take.mov"));
        let middle = NameFilter::new("a*b*c").unwrap();
        assert!(middle.matches("aXbYc") && middle.matches("abc") && !middle.matches("acb"));
        // Many stars do not take long.
        let nasty = NameFilter::new("*a*a*a*a*a*a*a*a*b").unwrap();
        assert!(!nasty.matches(&"a".repeat(5000)));
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_pattern_numbers_the_names_and_keeps_the_endings() {
        let rule = RenameRule::Pattern { pattern: "Holiday {n:3}.{ext}".into(), start: 9 };
        let rows = plan_rename(&names(&["b.jpg", "a.JPG", "notes"]), &[], &rule);
        let new: Vec<&str> = rows.iter().map(|r| r.new.as_str()).collect();
        assert_eq!(new, ["Holiday 009.jpg", "Holiday 010.JPG", "Holiday 011"]);
        assert!(rows.iter().all(|r| r.problem.is_none()));
        assert_eq!(rename_verdict(&rows), (true, "3 items will be renamed.".to_string()));

        let keep = RenameRule::Pattern { pattern: "{name} ({n}).{ext}".into(), start: 1 };
        assert_eq!(plan_rename(&names(&["a.b.txt"]), &[], &keep)[0].new, "a.b (1).txt");
    }

    #[test]
    fn a_wrong_pattern_is_named_and_stops_everything() {
        for (pattern, says) in [
            ("", "Type a pattern"),
            ("x {n", "has no “}”"),
            ("{date}", "“{date}” is not known"),
            ("{n:0}", "from 1 to 12"),
            ("{n:x}", "from 1 to 12"),
            ("a/b {n}", "cannot contain /"),
        ] {
            let rows = plan_rename(&names(&["a.txt"]), &[], &RenameRule::Pattern { pattern: pattern.into(), start: 1 });
            let problem = rows[0].problem.clone().unwrap_or_default();
            assert!(problem.contains(says), "{pattern:?}: {problem}");
            assert!(!rename_verdict(&rows).0);
        }
    }

    #[test]
    fn clashes_are_found_before_anything_is_renamed() {
        // Two selected items would get the same name.
        let same = RenameRule::Pattern { pattern: "clip.{ext}".into(), start: 1 };
        let rows = plan_rename(&names(&["a.mov", "b.mov", "c.txt"]), &[], &same);
        assert!(rows[0].problem.as_deref().unwrap().contains("Two or more items"));
        assert!(rows[1].problem.is_some());
        assert_eq!(rows[2].problem, None, "clip.txt is free");
        assert_eq!(
            rename_verdict(&rows),
            (false, "2 of 3 cannot be renamed like this. Nothing is renamed until every row is fine.".to_string())
        );

        // The new name belongs to something else in the folder (whatever its case).
        let replace = RenameRule::Replace { find: "draft".into(), with: "final".into() };
        let rows = plan_rename(&names(&["draft.txt", "other.txt"]), &names(&["FINAL.txt"]), &replace);
        assert_eq!(rows[0].problem.as_deref(), Some("“final.txt” already exists in this folder."));
        assert_eq!((rows[1].new.as_str(), rows[1].problem.clone()), ("other.txt", None), "unchanged rows are fine");

        // The new name is the old name of another selected item.
        let shift = RenameRule::Replace { find: "x".into(), with: "xy".into() };
        let rows = plan_rename(&names(&["x", "xy"]), &[], &shift);
        assert!(rows[0].problem.as_deref().unwrap().contains("old name of another selected item"));
    }

    #[test]
    fn find_and_replace_and_case_changes() {
        let replace = RenameRule::Replace { find: " copy".into(), with: "".into() };
        let rows = plan_rename(&names(&["a copy.txt", "b.txt"]), &[], &replace);
        assert_eq!(rows[0].new, "a.txt");
        assert_eq!(rename_verdict(&rows), (true, "1 item will be renamed; 1 keep their names.".to_string()));
        let nothing = plan_rename(&names(&["b.txt"]), &[], &replace);
        assert_eq!(rename_verdict(&nothing), (false, "No name would change.".to_string()));
        let empty = plan_rename(&names(&["b.txt"]), &[], &RenameRule::Replace { find: "".into(), with: "x".into() });
        assert_eq!(empty[0].problem.as_deref(), Some("Type the text to find."));

        let title = plan_rename(&names(&["my FIRST reel.MOV"]), &[], &RenameRule::Case(CaseChange::Title));
        assert_eq!(title[0].new, "My First Reel.MOV", "the ending keeps its case");
        assert!(title[0].problem.as_deref().unwrap().contains("Only the case would change"));
        let upper = plan_rename(&names(&["a1"]), &[], &RenameRule::Case(CaseChange::Upper));
        assert_eq!(upper[0].new, "A1");
    }

    #[test]
    fn rows_are_marked_against_the_other_pane() {
        let row = |name: &str, kind, size, time| Row::new(name, kind, size, time);
        let there = [
            row("same.txt", EntryKind::File, 5, Some(10_000)),
            row("Old.txt", EntryKind::File, 5, Some(10_000)),
            row("new.txt", EntryKind::File, 5, Some(90_000)),
            row("size.txt", EntryKind::File, 9, Some(10_000)),
            row("thing", EntryKind::Dir, 0, None),
            row("folder", EntryKind::Dir, 0, Some(1)),
        ];
        let other = other_side(there.iter());
        let mark = |r: Row| compare_mark(&r, &other);
        assert_eq!(mark(row("same.txt", EntryKind::File, 5, Some(11_500))), None, "within two seconds is the same");
        assert_eq!(mark(row("old.txt", EntryKind::File, 5, Some(50_000))), Some(Mark::Newer), "case does not matter");
        assert_eq!(mark(row("new.txt", EntryKind::File, 5, Some(10_000))), Some(Mark::Older));
        assert_eq!(mark(row("size.txt", EntryKind::File, 5, Some(10_000))), Some(Mark::SizeDiffers));
        assert_eq!(mark(row("size.txt", EntryKind::File, 5, None)), Some(Mark::SizeDiffers));
        assert_eq!(mark(row("alone.txt", EntryKind::File, 5, None)), Some(Mark::OnlyHere));
        assert_eq!(mark(row("thing", EntryKind::File, 5, None)), Some(Mark::KindDiffers));
        assert_eq!(mark(row("folder", EntryKind::Dir, 0, Some(99_999))), None, "folders are compared by name only");
        assert_eq!(Mark::OnlyHere.label(), "only here");
    }

    #[test]
    fn what_can_be_previewed() {
        assert_eq!(preview_plan("a.PNG", 10, false), PreviewPlan::Picture(PictureKind::Png));
        assert_eq!(preview_plan("a.jpeg", IMAGE_PREVIEW_BYTES, false), PreviewPlan::Picture(PictureKind::Jpeg));
        let PreviewPlan::No(why) = preview_plan("a.jpg", IMAGE_PREVIEW_BYTES + 1, false) else { panic!() };
        assert!(why.starts_with("Too large to preview: this picture is 16.0 MiB"), "{why}");
        assert_eq!(preview_plan("notes.txt", 100, false), PreviewPlan::Text { bytes: 100, whole: true });
        assert_eq!(
            preview_plan("big.log", 10 << 20, false),
            PreviewPlan::Text { bytes: TEXT_PREVIEW_BYTES, whole: false }
        );
        assert!(matches!(preview_plan("x", 0, false), PreviewPlan::No(_)));
        assert!(matches!(preview_plan("x", 5, true), PreviewPlan::No(_)));

        assert_eq!(as_text(b"plain\nlines").as_deref(), Some("plain\nlines"));
        assert_eq!(as_text(b"MZ\0\0binary"), None);
        assert_eq!(as_text(&[0xff; 64]), None, "bytes that are no text");
        // A cut inside a character at the very end still shows.
        let mut cut = "long enough text to be text, ending in é".as_bytes().to_vec();
        cut.pop();
        assert!(as_text(&cut).is_some());
    }

    #[test]
    fn tabs_are_saved_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("home"));
        assert_eq!(SavedTabs::load(&paths), SavedTabs::default());
        let at = |p: &str| Location::local(VPath::parse(p).unwrap());
        let saved = SavedTabs {
            left: SavedSide {
                tabs: vec![at("C:/a"), Location::new("media", VPath::parse("masters").unwrap())],
                active: 1,
            },
            right: SavedSide { tabs: vec![at("C:/b")], active: 0 },
        };
        saved.save(&paths).unwrap();
        assert_eq!(SavedTabs::load(&paths), saved);
        // A damaged file is the same as none; an active tab beyond the end is pulled back.
        std::fs::write(tabs_file(&paths), b"{ not json").unwrap();
        assert_eq!(SavedTabs::load(&paths), SavedTabs::default());
        let off = SavedTabs { left: SavedSide { tabs: vec![at("C:/a")], active: 7 }, ..Default::default() };
        off.save(&paths).unwrap();
        assert_eq!(SavedTabs::load(&paths).left.active, 0);
    }
}
