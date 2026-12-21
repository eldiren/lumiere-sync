//! Bookmarks: where they lead, and reading one that was typed.

use super::model::{display_path, parse_typed_path};
use super::tab_title;
use crate::bridge::AppState;
use crate::format::shorten;
use ls_config::Bookmark;
use ls_engine::Location;
use ls_vfs::VPath;

/// Where a bookmark leads.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Folder(Location),
    /// A folder for each side.
    Pair {
        left: Location,
        right: Location,
    },
}

/// The folder or folders a bookmark leads to. `None` when the file was edited by hand into something that is no path.
pub fn bookmark_target(b: &Bookmark) -> Option<Target> {
    let at = |remote: &str, path: &str| VPath::parse(path).ok().map(|path| Location::new(remote, path));
    let right = at(&b.remote, &b.path)?;
    Some(match &b.left {
        None => Target::Folder(right),
        Some(left) => Target::Pair { left: at(&left.remote, &left.path)?, right },
    })
}

/// One line for lists and menus: where a bookmark leads, each folder in at most `max` characters.
pub fn bookmark_place(b: &Bookmark, max: usize) -> String {
    let show = |l: &Location| {
        let path = display_path(l);
        // The top of this computer has no path on Windows.
        shorten(if path.is_empty() { "This computer" } else { &path }, max)
    };
    match bookmark_target(b) {
        Some(Target::Folder(at)) => show(&at),
        Some(Target::Pair { left, right }) => format!("{} ↔ {}", show(&left), show(&right)),
        None => format!("{}:{}", b.remote, b.path),
    }
}

/// The folder somebody typed to bookmark (`name:path`, or a path on this computer), and a free name for it.
pub fn typed_bookmark(state: &AppState, typed: &str) -> Result<(String, Location), String> {
    if typed.trim().is_empty() {
        return Err("Type a folder, such as media:/footage or D:\\Footage.".into());
    }
    let mut at = parse_typed_path(typed, &Location::local(VPath::root()))?;
    if !at.is_local() {
        let Some(remote) = state.remotes.get(&at.remote) else {
            return Err(format!("There is no remote named “{}”.", at.remote));
        };
        at.remote = remote.name.clone();
    }
    Ok((state.bookmarks.unique_name(&tab_title(&at)), at))
}
