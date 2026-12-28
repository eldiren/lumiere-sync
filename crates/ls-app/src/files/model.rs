//! What a file pane shows, without any UI: rows, sorting, selection,
//! type-ahead, typed paths and the wording of destructive prompts.

use gpui_kit::SharedString;
use ls_engine::{Dest, JobView, Location};
use ls_vfs::{Entry, EntryKind, VPath};
use std::cmp::Ordering;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub name: SharedString,
    /// Lower-case name, kept so sorting 100,000 rows does not allocate per comparison.
    key: Box<str>,
    pub size: u64,
    pub mtime_ms: Option<i64>,
    pub kind: EntryKind,
}

impl Row {
    pub fn new(name: &str, kind: EntryKind, size: u64, mtime_ms: Option<i64>) -> Self {
        Self { name: SharedString::from(name.to_string()), key: name.to_lowercase().into(), size, mtime_ms, kind }
    }
    pub fn from_entry(e: &Entry) -> Self {
        Self::new(e.name(), e.kind, e.size, e.mtime_ms)
    }
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }
    /// Dot files, and the system folders Windows keeps on every drive.
    pub fn is_hidden(&self) -> bool {
        self.name.starts_with('.')
            || self.name.starts_with('$')
            || self.key.as_ref() == "system volume information"
            || self.key.as_ref() == "desktop.ini"
            || self.key.as_ref() == "thumbs.db"
    }
    fn extension(&self) -> &str {
        match self.key.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => ext,
            _ => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Modified,
    Kind,
}

/// Compare names the way people read them: case-insensitive, and digit runs as numbers
/// (`take2` before `take10`). Both inputs are already lower-case.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.as_bytes(), b.as_bytes());
    loop {
        match (x.first(), y.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let take = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
                let (n, m) = (take(x), take(y));
                let (da, db) = (&x[..n], &y[..m]);
                let strip = |d: &[u8]| d.iter().position(|c| *c != b'0').unwrap_or(d.len());
                let (sa, sb) = (&da[strip(da)..], &db[strip(db)..]);
                let ord = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb)).then_with(|| n.cmp(&m));
                if ord != Ordering::Equal {
                    return ord;
                }
                x = &x[n..];
                y = &y[m..];
            }
            (Some(p), Some(q)) => {
                if p != q {
                    return p.cmp(q);
                }
                x = &x[1..];
                y = &y[1..];
            }
        }
    }
}

/// Folders always come first; within each group the chosen column decides, then the name.
pub fn compare(a: &Row, b: &Row, key: SortKey, descending: bool) -> Ordering {
    let folders_first = b.is_dir().cmp(&a.is_dir());
    if folders_first != Ordering::Equal {
        return folders_first;
    }
    let by_name = || natural_cmp(&a.key, &b.key);
    let ord = match key {
        SortKey::Name => by_name(),
        SortKey::Size => a.size.cmp(&b.size).then_with(by_name),
        SortKey::Modified => a.mtime_ms.cmp(&b.mtime_ms).then_with(by_name),
        SortKey::Kind => natural_cmp(a.extension(), b.extension()).then_with(by_name),
    };
    if descending { ord.reverse() } else { ord }
}

/// The rows of one folder and the order they are shown in.
#[derive(Debug, Clone)]
pub struct Listing {
    rows: Vec<Row>,
    /// Indexes into `rows`: filtered by the hidden setting, sorted by the chosen column.
    order: Vec<u32>,
    pub show_hidden: bool,
    sort: (SortKey, bool),
    /// UI-5: only names that match are shown.
    filter: Option<super::tools::NameFilter>,
    /// Rows that are not hidden files but do not match the filter.
    filtered_out: usize,
}

impl Default for Listing {
    fn default() -> Self {
        Self {
            rows: vec![],
            order: vec![],
            show_hidden: false,
            sort: (SortKey::Name, false),
            filter: None,
            filtered_out: 0,
        }
    }
}

impl Listing {
    pub fn clear(&mut self) {
        self.rows.clear();
        self.order.clear();
        self.filtered_out = 0;
    }
    /// Add entries as they arrive (UI-3) and put them in place.
    pub fn extend(&mut self, entries: impl IntoIterator<Item = Row>) {
        self.rows.extend(entries);
        self.rebuild();
    }
    pub fn set_sort(&mut self, key: SortKey, descending: bool) {
        self.sort = (key, descending);
        self.rebuild();
    }
    pub fn set_show_hidden(&mut self, show: bool) {
        self.show_hidden = show;
        self.rebuild();
    }
    /// UI-5: narrow the rows to the names that match what was typed. Empty text shows everything.
    pub fn set_filter(&mut self, text: &str) {
        self.filter = super::tools::NameFilter::new(text);
        self.rebuild();
    }
    pub fn is_filtered(&self) -> bool {
        self.filter.is_some()
    }
    /// Rows left out by the filter (hidden files are not counted here).
    pub fn filtered_out(&self) -> usize {
        self.filtered_out
    }
    /// Every row of the folder, whatever is shown.
    pub fn all_rows(&self) -> &[Row] {
        &self.rows
    }
    fn rebuild(&mut self) {
        let rows = &self.rows;
        let show = self.show_hidden;
        let filter = self.filter.as_ref();
        let mut left_out = 0;
        self.order = (0..rows.len() as u32)
            .filter(|i| show || !rows[*i as usize].is_hidden())
            .filter(|i| {
                let keep = filter.is_none_or(|f| f.matches_lower(&rows[*i as usize].key));
                left_out += usize::from(!keep);
                keep
            })
            .collect();
        self.filtered_out = left_out;
        let (key, desc) = self.sort;
        self.order.sort_unstable_by(|a, b| compare(&rows[*a as usize], &rows[*b as usize], key, desc));
    }
    /// Rows on screen.
    pub fn len(&self) -> usize {
        self.order.len()
    }
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
    /// Rows in the folder, hidden ones included.
    pub fn total(&self) -> usize {
        self.rows.len()
    }
    pub fn row(&self, ix: usize) -> Option<&Row> {
        self.order.get(ix).map(|i| &self.rows[*i as usize])
    }
    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.order.iter().position(|i| self.rows[*i as usize].name.as_ref() == name)
    }
    pub fn iter(&self) -> impl Iterator<Item = &Row> {
        self.order.iter().map(|i| &self.rows[*i as usize])
    }

    /// The next row whose name starts with `prefix`, searching from `from` and wrapping round.
    pub fn type_ahead(&self, prefix: &str, from: usize) -> Option<usize> {
        let p = prefix.to_lowercase();
        let n = self.len();
        if p.is_empty() || self.is_empty() {
            return None;
        }
        (0..n).map(|k| (from + k) % n).find(|ix| self.rows[self.order[*ix] as usize].key.starts_with(&p))
    }
}

/// Which rows are selected. Kept by name so it survives sorting and refreshing.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    names: HashSet<SharedString>,
    anchor: Option<SharedString>,
}

impl Selection {
    pub fn clear(&mut self) {
        self.names.clear();
        self.anchor = None;
    }
    pub fn len(&self) -> usize {
        self.names.len()
    }
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }
    /// Plain click or arrow key: only this row.
    pub fn set_single(&mut self, listing: &Listing, ix: usize) {
        self.names.clear();
        if let Some(r) = listing.row(ix) {
            self.names.insert(r.name.clone());
            self.anchor = Some(r.name.clone());
        }
    }
    /// Ctrl-click: add or remove this row.
    pub fn toggle(&mut self, listing: &Listing, ix: usize) {
        if let Some(r) = listing.row(ix) {
            if !self.names.remove(&r.name) {
                self.names.insert(r.name.clone());
            }
            self.anchor = Some(r.name.clone());
        }
    }
    /// Shift-click: everything from the last clicked row to this one.
    pub fn extend_to(&mut self, listing: &Listing, ix: usize) {
        let from = self.anchor.as_ref().and_then(|a| listing.index_of(a)).unwrap_or(ix);
        let (lo, hi) = if from <= ix { (from, ix) } else { (ix, from) };
        self.names.clear();
        for i in lo..=hi {
            if let Some(r) = listing.row(i) {
                self.names.insert(r.name.clone());
            }
        }
        if self.anchor.is_none() {
            self.anchor = listing.row(ix).map(|r| r.name.clone());
        }
    }
    pub fn select_all(&mut self, listing: &Listing) {
        self.names = listing.iter().map(|r| r.name.clone()).collect();
    }
    /// Forget rows that are no longer shown (after a refresh or a hidden-files change).
    pub fn prune(&mut self, listing: &Listing) {
        if self.names.is_empty() {
            return;
        }
        let shown: HashSet<&str> = listing.iter().map(|r| r.name.as_ref()).collect();
        self.names.retain(|n| shown.contains(n.as_ref()));
        if self.anchor.as_ref().is_some_and(|a| !shown.contains(a.as_ref())) {
            self.anchor = None;
        }
    }
    /// Selected rows in the order they are shown.
    pub fn rows<'a>(&'a self, listing: &'a Listing) -> impl Iterator<Item = &'a Row> {
        listing.iter().filter(|r| self.names.contains(&r.name))
    }
}

/// Where the person's own files start.
pub fn home_location() -> Location {
    std::env::home_dir()
        .and_then(|h| ls_backends::LocalBackend::vpath_for(&h).ok())
        .map(Location::local)
        .unwrap_or_else(|| Location::local(VPath::root()))
}

/// The path field's text for a location. Typing it back gives the same location.
pub fn display_path(loc: &Location) -> String {
    if loc.is_local() && loc.path.is_root() {
        return if cfg!(windows) { String::new() } else { "/".into() };
    }
    // `media:` alone means the folder the server starts in; this is the top.
    if !loc.is_local() && loc.path.is_root() {
        return format!("{}:/", loc.remote);
    }
    let s = loc.to_string();
    // `C:` alone means "the current folder on C:" to Windows; show the drive's top folder.
    if loc.is_local() && cfg!(windows) && loc.path.depth() == 1 { format!("{s}\\") } else { s }
}

/// Where a folder called `name` would be created inside `parent`, or why it cannot be.
pub fn folder_to_create(parent: &Location, name: &str) -> Result<Location, String> {
    if windows_names(parent) {
        if parent.path.is_root() {
            return Err("Open a drive there first.".into());
        }
        check_name_at(name, true)?;
    }
    parent.join(name).map_err(|e| e.message)
}

/// A short name for the place: the folder name, or the storage name at the top.
pub fn place_label(loc: &Location) -> String {
    match (loc.is_local(), loc.path.is_root()) {
        (true, true) => "This computer".into(),
        (true, false) => "This computer".into(),
        (false, _) => loc.remote.clone(),
    }
}

fn is_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// `name:` with no path after it: the remote, wherever it starts.
pub fn typed_remote(input: &str) -> Option<&str> {
    let name = input.trim().strip_suffix(':')?;
    (name.chars().count() > 1 && !name.contains([':', '/', '\\'])).then_some(name)
}

/// Turn what was typed into the path field into a location.
///
/// Accepts `remote:path`, absolute local paths (`C:\Footage`, `/srv/media`),
/// `~` for the home folder, and paths relative to the folder shown now.
pub fn parse_typed_path(input: &str, current: &Location) -> Result<Location, String> {
    let t = input.trim();
    let bad = |e: ls_vfs::Error| format!("That path cannot be used: {}", e.message);
    if t.is_empty() {
        return Ok(Location::local(VPath::root()));
    }
    if t == "~" || t.starts_with("~/") || t.starts_with("~\\") {
        let home = home_location();
        let rest = t[1..].replace('\\', "/");
        return home.join(&rest).map_err(bad);
    }
    let unified = t.replace('\\', "/");
    // `name:path` for a saved remote (a single letter is a drive, as on the command line).
    if let Some((head, rest)) = t.split_once(':') {
        let single = head.chars().count() == 1;
        if !head.is_empty() && !single && !head.contains(['/', '\\']) && !rest.starts_with("//") {
            return Ok(Location::new(head, VPath::parse(&rest.replace('\\', "/")).map_err(bad)?));
        }
    }
    let first = unified.split('/').next().unwrap_or("");
    if is_drive(first) {
        let drive = first.to_ascii_uppercase();
        let rest = &unified[first.len()..];
        return VPath::parse(&format!("{drive}{rest}")).map(Location::local).map_err(bad);
    }
    if unified.starts_with('/') {
        if !current.is_local() {
            return VPath::parse(&unified).map(|p| Location::new(current.remote.clone(), p)).map_err(bad);
        }
        if cfg!(windows) {
            // `\Footage` on Windows means the top of the drive shown now.
            let Some(drive) = current.path.components().next().filter(|c| is_drive(c)) else {
                return Err("Start the path with a drive, for example C:\\Footage.".into());
            };
            return VPath::parse(&format!("{drive}{unified}")).map(Location::local).map_err(bad);
        }
        return VPath::parse(&unified).map(Location::local).map_err(bad);
    }
    if current.is_local() && current.path.is_root() && cfg!(windows) {
        return Err("Start the path with a drive, for example C:\\Footage.".into());
    }
    current.join(&unified).map_err(bad)
}

/// A name for a new folder or a rename must be one plain name.
pub fn check_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("Type a name.".into());
    }
    if n == "." || n == ".." {
        return Err(format!("“{n}” cannot be used as a name."));
    }
    if n.contains(['/', '\\']) {
        return Err("A name cannot contain / or \\. To put it in another folder, move it there.".into());
    }
    if n.contains('\0') {
        return Err("That name contains a character that cannot be used.".into());
    }
    Ok(n.to_string())
}

/// Whether names in this place must follow the rules of Windows: files on this
/// computer when it runs Windows. The storage code refuses the same names.
pub fn windows_names(location: &Location) -> bool {
    cfg!(windows) && location.is_local()
}

const DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// [`check_name`], and for a place with Windows names also what Windows does
/// not keep as written: its device names, a dot at the end, and `< > : " | ? *`.
pub fn check_name_at(name: &str, windows: bool) -> Result<String, String> {
    // Looked at before the spaces around the name are dropped: a dot hides behind them.
    let n = check_name(name)?;
    if !windows {
        return Ok(n);
    }
    let stem = n.split('.').next().unwrap_or_default().trim_end();
    if DEVICE_NAMES.iter().any(|d| d.eq_ignore_ascii_case(stem)) {
        return Err(format!(
            "“{n}” cannot be used: Windows keeps the name {} for itself. Choose another name.",
            stem.to_ascii_uppercase()
        ));
    }
    if n.ends_with('.') {
        return Err("A name on this computer cannot end with a dot. Remove the dot at the end.".into());
    }
    if n.contains(['<', '>', ':', '"', '|', '?', '*']) || n.chars().any(|c| c.is_control()) {
        return Err("A name on this computer cannot contain < > : \" | ? * or line breaks.".into());
    }
    if !ls_vfs::NameRules::Windows.is_legal(&n) {
        return Err(format!("Windows does not allow the name “{n}”. Choose another name."));
    }
    Ok(n)
}

pub fn trash_name() -> &'static str {
    if cfg!(windows) { "Recycle Bin" } else { "Trash" }
}

pub struct DeletePrompt {
    pub title: String,
    pub description: String,
    pub ok_label: String,
}

/// VFS-4: say whether the delete can be undone before doing it.
///
/// `names` are the selected names (only the first is quoted), `to_trash` is
/// true when the files go to the recycle bin, `place` names the storage.
/// UI-16: a listing failure says what happened, that nothing changed, and what to do.
/// `place` is "this computer" or the remote's name.
pub fn listing_problem(place: &str, error: &str) -> String {
    let error = error.trim_end_matches('.');
    let next = if place == "this computer" {
        "Check that the folder still exists and that you are allowed to read it, then press “Try again”.".to_string()
    } else {
        format!("Press “Try again”, or check the address and sign-in of “{place}” on the Remotes page.")
    };
    format!("Problem: this folder could not be shown. {error}. Nothing was changed. {next}")
}

/// What the user is told before a share link is made.
pub fn share_question(gives_key: bool) -> &'static str {
    if gives_key {
        "Anyone who has the link can download this file until the link expires. To make that possible, Storj's link service receives the key that decrypts this file's folder. It is allowed to read only this file. For how many hours should the link work?"
    } else {
        "Anyone who has the link can download this file until the link expires. For how many hours should it work?"
    }
}

/// How many hours a share link works, from what was typed.
pub fn share_hours(typed: &str) -> Result<u64, String> {
    match typed.trim().parse::<u64>() {
        Ok(hours) if (1..=168).contains(&hours) => Ok(hours),
        _ => Err("Type a whole number of hours from 1 to 168 (168 hours is 7 days).".to_string()),
    }
}

/// What the Properties dialog shows: a note when the storage could not be asked, and named values.
pub fn properties(
    target: &Location,
    row: &Row,
    entry: Result<Entry, String>,
) -> (Option<String>, Vec<(String, String)>) {
    use crate::format::{date, entry_kind, human};
    let place = if target.is_local() { "This computer".to_string() } else { target.remote.clone() };
    let mut facts = vec![
        ("Name".to_string(), row.name.to_string()),
        ("Where".to_string(), place),
        ("Path".to_string(), display_path(target)),
        ("Kind".to_string(), entry_kind(row.kind, &row.name)),
    ];
    let (size, mtime) = match &entry {
        Ok(e) => (e.size, e.mtime_ms),
        Err(_) => (row.size, row.mtime_ms),
    };
    if !row.is_dir() {
        // Small sizes are already shown in bytes.
        let short = human(size);
        let text = if size < 1024 { short } else { format!("{short} ({size} bytes)") };
        facts.push(("Size".to_string(), text));
    }
    let modified = date(mtime);
    facts.push(("Modified".to_string(), if modified.is_empty() { "Not reported".to_string() } else { modified }));
    let note = match entry {
        Ok(e) => {
            if let Some(sum) = &e.checksum {
                facts.push(("Checksum".to_string(), format!("{:?} {}", sum.kind, sum.hex)));
            }
            if let Some(t) = e.content_type.filter(|t| !t.is_empty()) {
                facts.push(("Content type".to_string(), t));
            }
            if let Some(mode) = e.unix_mode {
                facts.push(("Permissions".to_string(), format!("{:o}", mode & 0o7777)));
            }
            if let Some(link) = e.link_target.filter(|t| !t.is_empty()) {
                facts.push(("Points to".to_string(), link));
            }
            if let Some(version) = e.version_id.filter(|t| !t.is_empty()) {
                facts.push(("Version".to_string(), version));
            }
            None
        }
        Err(error) => Some(format!(
            "The storage could not be asked for more ({}). These are the values from the folder listing.",
            error.trim_end_matches('.')
        )),
    };
    (note, facts)
}

pub fn delete_prompt(names: &[SharedString], any_folder: bool, to_trash: bool, place: &str) -> DeletePrompt {
    let what = match names {
        [one] => format!("“{one}”"),
        many => crate::format::items(many.len()),
    };
    let it = if names.len() == 1 { "it" } else { "them" };
    let folders = if any_folder { " Folders are deleted with everything in them." } else { "" };
    if to_trash {
        let bin = trash_name();
        DeletePrompt {
            title: format!("Move {what} to the {bin}?"),
            description: format!("You can restore {it} from the {bin} later.{folders}"),
            ok_label: format!("Move to {bin}"),
        }
    } else {
        DeletePrompt {
            title: format!("Permanently delete {what}?"),
            description: format!(
                "This deletes {it} from {place} right away. There is no recycle bin there, so it cannot be undone.{folders}"
            ),
            ok_label: "Delete permanently".into(),
        }
    }
}

/// Does a finished job change what the folder at `loc` contains?
pub fn job_touches(job: &JobView, loc: &Location) -> bool {
    let spec = &job.spec;
    let in_folder = |l: &Location| l.parent().as_ref() == Some(loc);
    if spec.sources.iter().any(in_folder) && job.kind != ls_engine::JobKind::Copy {
        return true;
    }
    match &spec.dest {
        Some(Dest::Into(d)) => d == loc,
        Some(Dest::Exact(d)) => in_folder(d),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_windows_would_not_keep_are_refused_before_anything_is_sent() {
        // Where Windows names do not apply (a remote, another system) these are ordinary names.
        for name in ["CON", "nul.txt", "report.", "a:b", "what?"] {
            assert_eq!(check_name_at(name, false).as_deref(), Ok(name), "{name}");
        }
        // The device names, with any ending and in any case.
        for name in ["CON", "con", "NUL.txt", "aux.tar.gz", "COM1", "lpt9.log", "PRN"] {
            let e = check_name_at(name, true).unwrap_err();
            assert!(e.contains("Windows keeps the name") && e.contains("Choose another name."), "{name}: {e}");
        }
        assert_eq!(
            check_name_at("nul.txt", true).unwrap_err(),
            "“nul.txt” cannot be used: Windows keeps the name NUL for itself. Choose another name."
        );
        // Names that only start like one are fine.
        for name in ["console.log", "COM10", "null", "auxiliary", "a.con"] {
            assert_eq!(check_name_at(name, true).as_deref(), Ok(name), "{name}");
        }
        assert_eq!(
            check_name_at("report.", true).unwrap_err(),
            "A name on this computer cannot end with a dot. Remove the dot at the end."
        );
        for name in ["a<b", "a>b", "a:b", "a\"b", "a|b", "what?", "*.txt", "two\tparts"] {
            let e = check_name_at(name, true).unwrap_err();
            assert_eq!(e, "A name on this computer cannot contain < > : \" | ? * or line breaks.", "{name}");
        }
        // What every place refuses is still refused first, with its own words.
        assert_eq!(check_name_at("", true), check_name(""));
        assert_eq!(check_name_at("a/b", true), check_name("a/b"));
        // Whatever passes here, the rules of the storage layer agree with.
        for name in ["plain.txt", "console.log", "ünï cödé.txt", ".hidden", "a.b.c"] {
            let checked = check_name_at(name, true).unwrap();
            assert!(ls_vfs::NameRules::Windows.is_legal(&checked), "{name}");
        }
    }
    use ls_engine::{JobKind, JobSpec, JobState};

    #[test]
    fn a_listing_failure_says_what_is_safe_and_what_to_do() {
        let remote = listing_problem("media", "connection refused.");
        assert_eq!(
            remote,
            "Problem: this folder could not be shown. connection refused. Nothing was changed. Press “Try again”, or check the address and sign-in of “media” on the Remotes page."
        );
        let local = listing_problem("this computer", "access denied");
        assert!(local.contains("access denied. Nothing was changed."), "{local}");
        assert!(local.contains("allowed to read it"), "{local}");
    }

    #[test]
    fn share_links_last_a_whole_number_of_hours() {
        assert!(share_question(true).contains("receives the key"));
        assert!(!share_question(false).contains("key"));
        assert_eq!(share_hours(" 24 "), Ok(24));
        assert_eq!(share_hours("168"), Ok(168));
        for wrong in ["0", "169", "1.5", "", "a day", "-3"] {
            assert!(share_hours(wrong).unwrap_err().contains("1 to 168"), "{wrong}");
        }
    }

    #[test]
    fn properties_come_from_the_storage_or_fall_back_to_the_listing() {
        let target = Location::new("media", VPath::parse("masters/reel.mov").unwrap());
        let row = Row::new("reel.mov", EntryKind::File, 2048, Some(0));
        let mut entry = Entry::file(target.path.clone(), 4096).with_mtime(Some(0));
        entry.content_type = Some("video/quicktime".into());
        entry.unix_mode = Some(0o100644);
        let (note, facts) = properties(&target, &row, Ok(entry));
        assert_eq!(note, None);
        let get = |name: &str| facts.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
        assert_eq!(get("Name"), Some("reel.mov"));
        assert_eq!(get("Where"), Some("media"));
        assert_eq!(get("Path"), Some("media:masters/reel.mov"));
        assert_eq!(get("Size"), Some("4.0 KiB (4096 bytes)"), "the storage's answer wins over the listing");
        assert_eq!(get("Content type"), Some("video/quicktime"));
        assert_eq!(get("Permissions"), Some("644"));

        let (note, facts) = properties(&target, &row, Err("timed out.".into()));
        assert_eq!(
            note.as_deref(),
            Some("The storage could not be asked for more (timed out). These are the values from the folder listing.")
        );
        assert!(facts.iter().any(|(n, v)| n == "Size" && v == "2.0 KiB (2048 bytes)"));
        // A folder has no size line.
        let folder = Row::new("masters", EntryKind::Dir, 0, None);
        let (_, facts) = properties(&target, &folder, Err("x".into()));
        assert!(facts.iter().all(|(n, _)| n != "Size"));
        assert!(facts.iter().any(|(n, v)| n == "Modified" && v == "Not reported"));
    }

    fn rows(names: &[&str]) -> Vec<Row> {
        names
            .iter()
            .map(|n| match n.strip_suffix('/') {
                Some(dir) => Row::new(dir, EntryKind::Dir, 0, None),
                None => Row::new(n, EntryKind::File, n.len() as u64, Some(n.len() as i64)),
            })
            .collect()
    }

    fn names(l: &Listing) -> Vec<String> {
        l.iter().map(|r| r.name.to_string()).collect()
    }

    #[test]
    fn natural_order() {
        assert_eq!(natural_cmp("take2", "take10"), Ordering::Less);
        assert_eq!(natural_cmp("take10", "take2"), Ordering::Greater);
        assert_eq!(natural_cmp("a", "b"), Ordering::Less);
        assert_eq!(natural_cmp("a1b", "a1c"), Ordering::Less);
        assert_eq!(natural_cmp("x007", "x7"), Ordering::Greater, "equal numbers: shorter spelling first");
        assert_eq!(natural_cmp("abc", "abc"), Ordering::Equal);
        assert_eq!(natural_cmp("ab", "abc"), Ordering::Less);
    }

    #[test]
    fn sorting_keeps_folders_first() {
        let mut l = Listing::default();
        l.extend(rows(&["b.txt", "raw/", "A.mov", "take10.mov", "take2.mov", "Archive/"]));
        assert_eq!(names(&l), ["Archive", "raw", "A.mov", "b.txt", "take2.mov", "take10.mov"]);
        l.set_sort(SortKey::Name, true);
        assert_eq!(names(&l), ["raw", "Archive", "take10.mov", "take2.mov", "b.txt", "A.mov"]);
        l.set_sort(SortKey::Size, false);
        assert_eq!(names(&l), ["Archive", "raw", "A.mov", "b.txt", "take2.mov", "take10.mov"]);
        l.set_sort(SortKey::Size, true);
        assert_eq!(names(&l)[2..], ["take10.mov", "take2.mov", "b.txt", "A.mov"]);
        l.set_sort(SortKey::Kind, false);
        assert_eq!(names(&l)[2..], ["A.mov", "take2.mov", "take10.mov", "b.txt"]);
        l.set_sort(SortKey::Modified, true);
        assert_eq!(names(&l)[2], "take10.mov");
    }

    #[test]
    fn hidden_rows_are_filtered_until_asked_for() {
        let mut l = Listing::default();
        l.extend(rows(&[".git/", "a.txt", ".env", "$RECYCLE.BIN/"]));
        assert_eq!(names(&l), ["a.txt"]);
        assert_eq!(l.total(), 4);
        l.set_show_hidden(true);
        assert_eq!(names(&l), ["$RECYCLE.BIN", ".git", ".env", "a.txt"]);
    }

    #[test]
    fn type_ahead_wraps_and_ignores_case() {
        let mut l = Listing::default();
        l.extend(rows(&["alpha", "Beta", "bravo", "charlie"]));
        assert_eq!(l.type_ahead("b", 0), Some(1));
        assert_eq!(l.type_ahead("b", 2), Some(2));
        assert_eq!(l.type_ahead("b", 3), Some(1), "wraps round");
        assert_eq!(l.type_ahead("BR", 0), Some(2));
        assert_eq!(l.type_ahead("z", 0), None);
        assert_eq!(l.type_ahead("", 0), None);
    }

    #[test]
    fn selection_with_ctrl_and_shift() {
        let mut l = Listing::default();
        l.extend(rows(&["a", "b", "c", "d", "e"]));
        let mut s = Selection::default();
        let picked = |s: &Selection, l: &Listing| s.rows(l).map(|r| r.name.to_string()).collect::<Vec<_>>();
        s.set_single(&l, 1);
        assert_eq!(picked(&s, &l), ["b"]);
        s.extend_to(&l, 3);
        assert_eq!(picked(&s, &l), ["b", "c", "d"]);
        s.extend_to(&l, 0);
        assert_eq!(picked(&s, &l), ["a", "b"], "the range pivots on the first clicked row");
        s.toggle(&l, 4);
        assert_eq!(picked(&s, &l), ["a", "b", "e"]);
        s.toggle(&l, 0);
        assert_eq!(picked(&s, &l), ["b", "e"]);
        // Sorting the other way keeps the same files selected.
        l.set_sort(SortKey::Name, true);
        assert_eq!(picked(&s, &l), ["e", "b"]);
        s.select_all(&l);
        assert_eq!(s.len(), 5);
        // A refresh without "c" drops it from the selection.
        let mut fresh = Listing::default();
        fresh.extend(rows(&["a", "b", "d", "e"]));
        s.prune(&fresh);
        assert_eq!(s.len(), 4);
        assert!(!s.contains("c"));
    }

    #[test]
    fn a_hundred_thousand_rows_sort_quickly() {
        let mut l = Listing::default();
        let started = std::time::Instant::now();
        l.extend((0..100_000u32).rev().map(|i| Row::new(&format!("clip{i}.mov"), EntryKind::File, i as u64, None)));
        l.set_sort(SortKey::Size, true);
        l.set_sort(SortKey::Name, false);
        assert_eq!(l.len(), 100_000);
        assert_eq!(l.row(0).unwrap().name.as_ref(), "clip0.mov");
        assert_eq!(l.row(99_999).unwrap().name.as_ref(), "clip99999.mov");
        assert!(started.elapsed().as_secs() < 5, "three sorts of 100,000 rows took {:?}", started.elapsed());
    }

    #[test]
    fn typed_paths() {
        let remote = Location::new("media", VPath::parse("masters/2026").unwrap());
        assert_eq!(
            parse_typed_path("media:masters", &remote).unwrap(),
            Location::new("media", VPath::parse("masters").unwrap())
        );
        assert_eq!(parse_typed_path("vault:", &remote).unwrap(), Location::new("vault", VPath::root()));
        assert_eq!(
            parse_typed_path("raw", &remote).unwrap(),
            Location::new("media", VPath::parse("masters/2026/raw").unwrap())
        );
        assert_eq!(
            parse_typed_path("/other", &remote).unwrap(),
            Location::new("media", VPath::parse("other").unwrap())
        );
        assert!(parse_typed_path("../up", &remote).is_err());
        assert_eq!(parse_typed_path("  ", &remote).unwrap(), Location::local(VPath::root()));

        let local = Location::local(VPath::parse("D:/Footage").unwrap());
        assert_eq!(
            parse_typed_path(r"C:\Users\me", &local).unwrap(),
            Location::local(VPath::parse("C:/Users/me").unwrap())
        );
        assert_eq!(parse_typed_path("c:", &local).unwrap(), Location::local(VPath::parse("C:").unwrap()));
        assert_eq!(parse_typed_path(r"C:\", &local).unwrap(), Location::local(VPath::parse("C:").unwrap()));
        assert_eq!(
            parse_typed_path("raw\\day1", &local).unwrap(),
            Location::local(VPath::parse("D:/Footage/raw/day1").unwrap())
        );
        if cfg!(windows) {
            assert_eq!(
                parse_typed_path(r"\Other", &local).unwrap(),
                Location::local(VPath::parse("D:/Other").unwrap())
            );
            assert!(parse_typed_path("raw", &Location::local(VPath::root())).is_err());
            assert_eq!(display_path(&Location::local(VPath::parse("C:").unwrap())), "C:\\");
            assert_eq!(display_path(&local), "D:\\Footage");
        }
        assert_eq!(display_path(&remote), "media:masters/2026");
        assert_eq!(typed_remote(" media: "), Some("media"));
        for other in ["media:/", "media:raw", "C:", "a/b:", "http://x:", "", ":"] {
            assert_eq!(typed_remote(other), None, "{other}");
        }
        let top = Location::new("media", VPath::root());
        assert_eq!(parse_typed_path(&display_path(&top), &local).unwrap(), top);
        assert_eq!(typed_remote(&display_path(&top)), None);
        // What is shown parses back to the same place.
        assert_eq!(parse_typed_path(&display_path(&remote), &local).unwrap(), remote);
        assert_eq!(parse_typed_path(&display_path(&local), &local).unwrap(), local);
        if cfg!(windows) {
            // Only a drive tells a path of this computer from one on the remote.
            assert_eq!(parse_typed_path(&display_path(&local), &remote).unwrap(), local);
        }
        let home = parse_typed_path("~", &remote).unwrap();
        assert!(home.is_local() && !home.path.is_root());
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(check_name("  new folder "), Ok("new folder".into()));
        assert!(check_name("").is_err());
        assert!(check_name("..").is_err());
        assert!(check_name("a/b").is_err());
        assert!(check_name("a\\b").is_err());
    }

    #[test]
    fn delete_wording_says_whether_it_can_be_undone() {
        let one = [SharedString::from("reel.mov")];
        let p = delete_prompt(&one, false, true, "This computer");
        assert_eq!(p.title, format!("Move “reel.mov” to the {}?", trash_name()));
        assert!(p.description.contains("restore it"), "{}", p.description);
        assert_eq!(p.ok_label, format!("Move to {}", trash_name()));

        let many = [SharedString::from("a"), SharedString::from("b"), SharedString::from("c")];
        let p = delete_prompt(&many, true, false, "media");
        assert_eq!(p.title, "Permanently delete 3 items?");
        assert!(p.description.contains("from media right away"), "{}", p.description);
        assert!(p.description.contains("cannot be undone"), "{}", p.description);
        assert!(p.description.contains("everything in them"), "{}", p.description);
        assert_eq!(p.ok_label, "Delete permanently");
    }

    #[test]
    fn finished_jobs_refresh_the_folders_they_changed() {
        let folder = |s: &str| Location::local(VPath::parse(s).unwrap());
        let view = |spec: JobSpec| JobView {
            rolling_back: false,
            link_expired: false,
            queue_position: None,
            id: 1,
            kind: spec.kind,
            label: String::new(),
            state: JobState::Done,
            created_ms: 0,
            finished_ms: None,
            error: None,
            total_items: 0,
            done_items: 0,
            failed_items: 0,
            skipped_items: 0,
            total_bytes: 0,
            done_bytes: 0,
            scan_done: true,
            move_method: None,
            rate_bps: 0.0,
            spec,
        };
        let copy = view(JobSpec::copy(vec![folder("C:/a/x.txt")], Dest::Into(folder("C:/b"))));
        assert_eq!(copy.kind, JobKind::Copy);
        assert!(job_touches(&copy, &folder("C:/b")));
        assert!(!job_touches(&copy, &folder("C:/a")), "copying leaves the source folder as it was");
        let mv = view(JobSpec::mv(vec![folder("C:/a/x.txt")], Dest::Into(folder("C:/b"))));
        assert!(job_touches(&mv, &folder("C:/a")) && job_touches(&mv, &folder("C:/b")));
        let rename = view(JobSpec::mv(vec![folder("C:/a/x.txt")], Dest::Exact(folder("C:/a/y.txt"))));
        assert!(job_touches(&rename, &folder("C:/a")) && !job_touches(&rename, &folder("C:/b")));
        let delete = view(JobSpec::delete(vec![folder("C:/a/x.txt")]));
        assert!(job_touches(&delete, &folder("C:/a")) && !job_touches(&delete, &folder("C:")));
    }
}
