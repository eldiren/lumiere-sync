//! Import of FreeFileSync `.ffs_gui` and `.ffs_batch` files (spec §9).
//!
//! Only the documented XML layout is read. Whatever has no equivalent here is
//! reported in [`FfsImport::notes`] instead of being dropped.

use crate::error::{Result, SyncError};
use crate::model::{
    CompareBy, CustomActions, DeletionPolicy, Direction, Filters, FolderPair, Mode, Retention, SyncJob, TimeRule,
};
use ls_engine::Location;
use ls_vfs::VPath;
use roxmltree::{Document, Node};
use std::path::Path;

/// A remote that has to be created before an imported job can run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNeeded {
    /// The remote name used in the imported job's locations.
    pub name: String,
    /// `sftp`, `ftp` or `ftps`.
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    /// The folder on the server.
    pub path: String,
    /// The file held a saved password. It is not imported.
    pub had_saved_password: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FfsImport {
    pub jobs: Vec<SyncJob>,
    /// Everything that could not be translated exactly, in plain language.
    pub notes: Vec<String>,
    pub remotes_needed: Vec<RemoteNeeded>,
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.is_element() && c.has_tag_name(name))
}

fn text<'a>(n: Node<'a, '_>) -> &'a str {
    n.text().map(str::trim).unwrap_or("")
}

fn items(n: Node<'_, '_>) -> Vec<String> {
    n.children().filter(|c| c.is_element() && c.has_tag_name("Item")).map(|c| text(c).to_string()).collect()
}

fn direction(s: &str) -> Option<Direction> {
    match s.trim() {
        "left" => Some(Direction::Left),
        "right" => Some(Direction::Right),
        "none" | "" => Some(Direction::None),
        _ => None,
    }
}

struct Ctx<'a> {
    notes: &'a mut Vec<String>,
    remotes: &'a mut Vec<RemoteNeeded>,
}

impl Ctx<'_> {
    fn note(&mut self, s: impl Into<String>) {
        let s = s.into();
        if !self.notes.contains(&s) {
            self.notes.push(s);
        }
    }

    /// Translate a FreeFileSync folder phrase. `None` (with a note) when it cannot be used.
    fn location(&mut self, phrase: &str, what: &str) -> Option<Location> {
        let phrase = phrase.trim();
        if phrase.is_empty() {
            self.note(format!("{what} is empty in the FreeFileSync file."));
            return None;
        }
        let lower = phrase.to_ascii_lowercase();
        for scheme in ["sftp", "ftps", "ftp"] {
            if let Some(rest) = lower.starts_with(&format!("{scheme}://")).then(|| &phrase[scheme.len() + 3..]) {
                return self.remote(scheme, rest, what);
            }
        }
        if let Some((scheme, _)) =
            phrase.split_once(':').filter(|(s, _)| s.len() > 1 && s.chars().all(|c| c.is_ascii_alphabetic()))
        {
            self.note(format!(
                "{what} uses \"{scheme}:\" storage, which cannot be imported. Create a remote for it and choose the folder again."
            ));
            return None;
        }
        if phrase.contains('%') {
            self.note(format!(
                "{what} (\"{phrase}\") uses a FreeFileSync placeholder between % signs. Choose the folder again."
            ));
            return None;
        }
        if phrase.starts_with('[') {
            self.note(format!("{what} (\"{phrase}\") refers to a drive by its label. Choose the folder again."));
            return None;
        }
        if phrase.starts_with('~') {
            self.note(format!("{what} (\"{phrase}\") is relative to the home folder. Choose the folder again."));
            return None;
        }
        if phrase.starts_with("\\\\") || phrase.starts_with("//") {
            self.note(format!("{what} (\"{phrase}\") is a network share. Check that it opens correctly."));
        }
        match VPath::parse(&phrase.replace('\\', "/")) {
            Ok(p) if !p.is_root() => Some(Location::local(p)),
            _ => {
                self.note(format!("{what} (\"{phrase}\") is not a folder path that can be used."));
                None
            }
        }
    }

    fn remote(&mut self, scheme: &str, rest: &str, what: &str) -> Option<Location> {
        // `user:pass@host:port/path|option=value|...`; the options may hold a password.
        let (url, options) = rest.split_once('|').unwrap_or((rest, ""));
        let (authority, path) = match url.find('/') {
            Some(i) => (&url[..i], &url[i..]),
            None => (url, "/"),
        };
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let (user, inline_password) = match userinfo.map(|u| u.split_once(':').unwrap_or((u, ""))) {
            Some((u, p)) => (Some(u.to_string()).filter(|u| !u.is_empty()), !p.is_empty()),
            None => (None, false),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse::<u16>().ok()),
            _ => (hostport, None),
        };
        if host.is_empty() {
            self.note(format!("{what} has a {scheme} address without a server name."));
            return None;
        }
        let had_saved_password =
            inline_password || options.split('|').any(|o| o.starts_with("pass64=") || o.starts_with("pass="));
        let name: String =
            host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '-' }).collect();
        let vpath = VPath::parse(path).ok()?;
        let needed = RemoteNeeded {
            name: name.clone(),
            scheme: scheme.to_string(),
            host: host.to_string(),
            port,
            user: user.clone(),
            path: path.to_string(),
            had_saved_password,
        };
        let who = user.map(|u| format!("{u}@")).unwrap_or_default();
        self.note(format!(
            "{what} needs a remote: create a {} remote named \"{name}\" for {who}{host}{} (folder {path}).",
            scheme.to_uppercase(),
            port.map(|p| format!(":{p}")).unwrap_or_default()
        ));
        if had_saved_password {
            self.note(format!("The password saved for {host} was not imported. Enter it when you create the remote."));
        }
        if options.split('|').any(|o| o.starts_with("keyfile=")) {
            self.note(format!(
                "{host} used a key file in FreeFileSync. Choose the key again when you create the remote."
            ));
        }
        if !self.remotes.iter().any(|r| r.name == needed.name && r.scheme == needed.scheme && r.user == needed.user) {
            self.remotes.push(needed);
        }
        Some(Location::new(name, vpath))
    }

    fn compare(&mut self, n: Node<'_, '_>, job: &mut SyncJob) {
        if let Some(v) = child(n, "Variant") {
            job.compare = match text(v) {
                "Content" => CompareBy::Content,
                "Size" => CompareBy::Size,
                "TimeAndSize" | "" => CompareBy::TimeAndSize,
                other => {
                    self.note(format!("The comparison method \"{other}\" is unknown. Time and size is used."));
                    CompareBy::TimeAndSize
                }
            };
        }
        if let Some(s) = child(n, "Symlinks")
            && !matches!(text(s), "Exclude" | "")
        {
            self.note(format!("FreeFileSync handled symbolic links (\"{}\"). Lumiere Sync skips links.", text(s)));
        }
        if let Some(t) = child(n, "IgnoreTimeShift") {
            for part in text(t).split([',', ';', ' ']).filter(|p| !p.is_empty()) {
                if matches!(part, "1" | "1:00" | "01:00") {
                    job.ignore_one_hour_shift = true;
                } else {
                    self.note(format!(
                        "Ignoring a time shift of {part} hours is not supported. Only exactly one hour can be ignored."
                    ));
                }
            }
        }
    }

    fn directions(&mut self, n: Node<'_, '_>, job: &mut SyncJob) {
        use Direction::{Left, None as Stay, Right};
        let attr = |node: Node<'_, '_>, name: &str| direction(node.attribute(name).unwrap_or("")).unwrap_or(Stay);
        if let Some(d) = child(n, "Differences") {
            let c = CustomActions {
                left_only: attr(d, "LeftOnly"),
                right_only: attr(d, "RightOnly"),
                left_newer: attr(d, "LeftNewer"),
                right_newer: attr(d, "RightNewer"),
                different: Stay,
            };
            job.mode = match (c.left_only, c.left_newer, c.right_newer, c.right_only) {
                (Right, Right, Right, Right) => Mode::Mirror,
                (Right, Right, Stay, Stay) => Mode::Update,
                _ => Mode::Custom(c),
            };
        } else if let Some(ch) = child(n, "Changes") {
            let side = |name: &str| {
                let s = child(ch, name);
                let a = |k: &str| s.map(|s| attr(s, k)).unwrap_or(Stay);
                (a("Create"), a("Update"), a("Delete"))
            };
            let (l, r) = (side("Left"), side("Right"));
            job.mode = match (l, r) {
                ((Right, Right, Right), (Left, Left, Left)) => Mode::TwoWay,
                ((Right, Right, Right), (Right, Right, Right)) => Mode::Mirror,
                ((Right, Right, Stay), (Stay, Stay, Stay)) => Mode::Update,
                _ => {
                    self.note(
                        "The synchronization used custom rules based on what changed since the last run. They were translated to custom rules per kind of difference; the rules for deletions could not be kept. Check the job's rules.",
                    );
                    Mode::Custom(CustomActions {
                        left_only: l.0,
                        right_only: r.0,
                        left_newer: l.1,
                        right_newer: r.1,
                        different: Stay,
                    })
                }
            };
        } else if let Some(v) = child(n, "Variant") {
            // Layout used before FreeFileSync 13.
            job.mode = match text(v) {
                "TwoWay" => Mode::TwoWay,
                "Mirror" => Mode::Mirror,
                "Update" => Mode::Update,
                "Custom" => {
                    let c = child(n, "CustomDirections");
                    let get = |k: &str| c.and_then(|c| child(c, k)).and_then(|x| direction(text(x))).unwrap_or(Stay);
                    if c.and_then(|c| child(c, "Conflict")).is_some_and(|x| !matches!(text(x), "none" | "")) {
                        self.note("FreeFileSync resolved conflicts in a fixed direction. Lumiere Sync asks instead; change the job's conflict rule if you want otherwise.");
                    }
                    Mode::Custom(CustomActions {
                        left_only: get("LeftOnly"),
                        right_only: get("RightOnly"),
                        left_newer: get("LeftNewer"),
                        right_newer: get("RightNewer"),
                        different: get("Different"),
                    })
                }
                other => {
                    self.note(format!(
                        "The synchronization type \"{other}\" is unknown. Two-way is used; check the job."
                    ));
                    Mode::TwoWay
                }
            };
            if let Some(m) = child(n, "DetectMovedFiles") {
                job.detect_moves = text(m) != "false";
            }
        }
    }

    fn synchronize(&mut self, n: Node<'_, '_>, job: &mut SyncJob) {
        self.directions(n, job);
        let folder = child(n, "VersioningFolder");
        match child(n, "DeletionPolicy").map(text) {
            Some("Permanent") => job.deleted = DeletionPolicy::Permanent,
            Some("RecycleBin") => job.deleted = DeletionPolicy::RecycleBin,
            Some("") | None => {}
            Some("Versioning") => {
                let phrase = folder.map(text).unwrap_or("");
                match self.location(phrase, "The versions folder") {
                    Some(loc) => {
                        let num = |k: &str| folder.and_then(|f| f.attribute(k)).and_then(|v| v.parse::<u32>().ok()).filter(|v| *v > 0);
                        let keep = Retention { max_age_days: num("MaxAge"), min_count: num("MinCount"), max_count: num("MaxCount") };
                        match folder.and_then(|f| f.attribute("Style")).unwrap_or("Replace") {
                            "TimeStamp-File" => {}
                            "Replace" => self.note("FreeFileSync kept one old copy per file in the versions folder. Lumiere Sync keeps every old copy under a dated name; set a limit in the job if you want fewer."),
                            other => self.note(format!("The versions folder layout \"{other}\" is not available. Old copies get the date in their file name instead.")),
                        }
                        job.deleted = DeletionPolicy::Versioning { folder: loc, keep };
                    }
                    None => self.note("Deleted files were kept in a versions folder that could not be imported. The recycle bin is used until you choose a versions folder."),
                }
            }
            Some(other) => self.note(format!("The deletion setting \"{other}\" is unknown. The recycle bin is used.")),
        }
    }

    fn filter(&mut self, n: Node<'_, '_>) -> Filters {
        let mut f = Filters::default();
        let clean = |list: Vec<String>| -> Vec<String> {
            list.into_iter().map(|p| p.replace('\\', "/")).filter(|p| !p.trim().is_empty()).collect()
        };
        if let Some(i) = child(n, "Include") {
            f.include = clean(items(i)).into_iter().filter(|p| p != "*").collect();
        }
        if let Some(e) = child(n, "Exclude") {
            f.exclude = clean(items(e));
        }
        let mut size = |name: &str| -> Option<u64> {
            let s = child(n, name)?;
            let v: u64 = text(s).parse().ok()?;
            let unit = match s.attribute("Unit").unwrap_or("None") {
                "None" => return None,
                "Byte" => 1,
                "KB" => 1024,
                "MB" => 1024 * 1024,
                other => {
                    self.note(format!(
                        "The size filter unit \"{other}\" is unknown; that size filter was not imported."
                    ));
                    return None;
                }
            };
            Some(v.saturating_mul(unit))
        };
        f.min_size = size("SizeMin");
        f.max_size = size("SizeMax");
        if let Some(t) = child(n, "TimeSpan") {
            match (t.attribute("Type").unwrap_or("None"), text(t).parse::<u32>().ok()) {
                ("None", _) => {}
                ("x-days", Some(days)) => f.newer_than = Some(TimeRule::Days(days)),
                (other, _) => self.note(format!(
                    "The date filter \"{other}\" has no equivalent and was not imported. Add a \"newer than\" filter if you need it."
                )),
            }
        }
        f
    }
}

/// FreeFileSync applies the pair's filter on top of the main one.
fn merge_filters(main: &Filters, local: Filters, ctx: &mut Ctx<'_>, pair: usize) -> Filters {
    let mut out = main.clone();
    out.exclude.extend(local.exclude);
    out.exclude.dedup();
    if out.include.is_empty() {
        out.include = local.include;
    } else if !local.include.is_empty() {
        ctx.note(format!(
            "Folder pair {pair} has its own include filter on top of the main one. Only the main include filter was imported; check the job's filters."
        ));
    }
    out.min_size = out.min_size.max(local.min_size);
    out.max_size = match (out.max_size, local.max_size) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    out.newer_than = out.newer_than.or(local.newer_than);
    out
}

/// Translate the text of a `.ffs_gui` or `.ffs_batch` file. `name` names the
/// resulting job (usually the file name without its extension).
pub fn import_ffs(xml: &str, name: &str) -> Result<FfsImport> {
    let bad = |why: String| SyncError::Import(format!("This is not a FreeFileSync job file that can be read: {why}"));
    let doc = Document::parse(xml.trim_start_matches('\u{feff}')).map_err(|e| bad(e.to_string()))?;
    let root = doc.root_element();
    if !root.has_tag_name("FreeFileSync") {
        return Err(bad("the file does not start with a FreeFileSync element".into()));
    }
    match root.attribute("XmlType") {
        Some("GUI") | Some("BATCH") => {}
        Some("GLOBAL") => {
            return Err(SyncError::Import("This file holds FreeFileSync's program settings, not a job.".into()));
        }
        other => return Err(bad(format!("unknown file type {:?}", other.unwrap_or("")))),
    }
    let mut out = FfsImport::default();
    let mut ctx = Ctx { notes: &mut out.notes, remotes: &mut out.remotes_needed };

    let placeholder = Location::local(VPath::root());
    let mut base = SyncJob::new(name, placeholder.clone(), placeholder, Mode::TwoWay);
    base.pairs.clear();
    if let Some(n) = child(root, "Notes") {
        base.description = text(n).to_string();
    }
    if let Some(c) = child(root, "Compare") {
        ctx.compare(c, &mut base);
    }
    if let Some(s) = child(root, "Synchronize") {
        ctx.synchronize(s, &mut base);
    }
    if let Some(f) = child(root, "Filter") {
        base.filters = ctx.filter(f);
    }

    // Settings without an equivalent are listed unless they are at their default.
    for n in root.children().filter(|c| c.is_element()) {
        let tag = n.tag_name().name();
        match tag {
            "Notes" | "Compare" | "Synchronize" | "Filter" | "FolderPairs" | "GridViewType" | "Gui" => {}
            "Errors" => {
                if n.attribute("Ignore") == Some("true") {
                    ctx.note("FreeFileSync was set to ignore errors. Lumiere Sync always reports them.");
                }
                if n.attribute("Retry").is_some_and(|r| r != "0") {
                    ctx.note(
                        "The automatic retry count was not imported. Lumiere Sync retries network errors by itself.",
                    );
                }
            }
            "PostSyncCommand" if !text(n).is_empty() => {
                ctx.note(format!("The command to run after synchronization (\"{}\") was not imported.", text(n)));
            }
            "LogFolder" if !text(n).is_empty() => ctx.note("The custom log folder was not imported."),
            "EmailNotification" if !text(n).is_empty() => ctx.note("E-mail notifications were not imported."),
            "PostSyncCommand" | "LogFolder" | "EmailNotification" => {}
            "Batch" => {
                if let Some(a) = child(n, "PostSyncAction").filter(|a| !matches!(text(*a), "None" | "")) {
                    ctx.note(format!("The action after a batch run (\"{}\") was not imported.", text(a)));
                }
                if let Some(e) = child(n, "ErrorDialog").filter(|e| !matches!(text(*e), "Show" | "")) {
                    ctx.note(format!(
                        "The batch error handling (\"{}\") was not imported. Scheduled runs never wait for an answer.",
                        text(e)
                    ));
                }
            }
            other => ctx.note(format!("The FreeFileSync setting \"{other}\" was not imported.")),
        }
    }

    let pairs: Vec<Node<'_, '_>> = child(root, "FolderPairs")
        .map(|fp| fp.children().filter(|c| c.is_element() && c.has_tag_name("Pair")).collect())
        .unwrap_or_default();
    if pairs.is_empty() {
        ctx.note("The file has no folder pairs.");
    }
    // Pairs with their own settings become jobs of their own.
    let mut extra: Vec<SyncJob> = Vec::new();
    for (i, p) in pairs.iter().enumerate() {
        let n = i + 1;
        let left = ctx.location(child(*p, "Left").map(text).unwrap_or(""), &format!("The left folder of pair {n}"));
        let right = ctx.location(child(*p, "Right").map(text).unwrap_or(""), &format!("The right folder of pair {n}"));
        let (Some(left), Some(right)) = (left, right) else {
            ctx.note(format!("Folder pair {n} was not imported because one of its folders could not be translated."));
            continue;
        };
        let pair = FolderPair::new(left, right);
        let (lc, ls, lf) = (child(*p, "Compare"), child(*p, "Synchronize"), child(*p, "Filter"));
        if lc.is_none() && ls.is_none() && lf.is_none() {
            base.pairs.push(pair);
            continue;
        }
        let mut own = base.clone();
        own.pairs = vec![pair];
        if let Some(c) = lc {
            ctx.compare(c, &mut own);
        }
        if let Some(s) = ls {
            ctx.synchronize(s, &mut own);
        }
        if let Some(f) = lf {
            let local = ctx.filter(f);
            own.filters = merge_filters(&base.filters, local, &mut ctx, n);
        }
        if own.mode == base.mode
            && own.compare == base.compare
            && own.deleted == base.deleted
            && own.filters == base.filters
            && own.ignore_one_hour_shift == base.ignore_one_hour_shift
        {
            base.pairs.push(own.pairs.remove(0));
        } else {
            ctx.note(format!("Folder pair {n} has its own settings, so it was imported as a separate job."));
            extra.push(own);
        }
    }
    if !base.pairs.is_empty() {
        out.jobs.push(base);
    }
    for mut j in extra {
        if !out.jobs.is_empty() {
            j.name = format!("{name} ({})", out.jobs.len() + 1);
        }
        out.jobs.push(j);
    }
    Ok(out)
}

/// Read and translate a `.ffs_gui` or `.ffs_batch` file. The file is not changed.
pub fn import_ffs_file(path: &Path) -> Result<FfsImport> {
    let bytes =
        std::fs::read(path).map_err(|e| SyncError::Import(format!("{} could not be read: {e}", path.display())))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| SyncError::Import(format!("{} is not a text file in UTF-8.", path.display())))?;
    let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Imported job".into());
    import_ffs(&text, &name)
}
