//! Bookmarks: folders a person wants to get back to, on this computer or on a
//! saved remote, alone or as a pair for both sides. Kept in `bookmarks.toml`.

use crate::{ConfigError, Paths, Result, write_atomic};
use serde::{Deserialize, Serialize};

/// A folder, as in `remote:path`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// The saved remote; empty for this computer.
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub path: String,
}

impl Place {
    fn is_at(&self, remote: &str, path: &str) -> bool {
        self.remote.eq_ignore_ascii_case(remote) && self.path == path
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub name: String,
    /// The saved remote; empty for this computer.
    #[serde(default)]
    pub remote: String,
    /// The folder, as in `remote:path`.
    #[serde(default)]
    pub path: String,
    /// A pair: opening it also browses both sides together.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub together: bool,
    /// A pair: opening it also marks the differences between the sides.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compare: bool,
    /// Makes this a pair: the folder for the left side. `remote` and `path` are then for the right side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<Place>,
}

impl Bookmark {
    /// Only this folder, not a pair it is part of.
    fn is_at(&self, remote: &str, path: &str) -> bool {
        self.left.is_none() && self.remote.eq_ignore_ascii_case(remote) && self.path == path
    }

    fn same_folders(&self, other: &Bookmark) -> bool {
        let left = match (&self.left, &other.left) {
            (None, None) => true,
            (Some(a), Some(b)) => a.is_at(&b.remote, &b.path),
            _ => false,
        };
        left && self.remote.eq_ignore_ascii_case(&other.remote) && self.path == other.path
    }

    fn uses(&self, remote: &str) -> bool {
        self.remote.eq_ignore_ascii_case(remote)
            || self.left.as_ref().is_some_and(|l| l.remote.eq_ignore_ascii_case(remote))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmarks {
    #[serde(default = "one")]
    pub version: u32,
    #[serde(default, rename = "bookmark")]
    pub list: Vec<Bookmark>,
}

fn one() -> u32 {
    1
}

impl Bookmarks {
    pub fn load(paths: &Paths) -> Result<Self> {
        let f = paths.bookmarks_file();
        let shown = f.display().to_string();
        match std::fs::read_to_string(&f) {
            Ok(t) => toml::from_str(&t).map_err(|e| ConfigError::Parse(shown, e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self { version: 1, list: vec![] }),
            Err(e) => Err(ConfigError::Read(shown, e.to_string())),
        }
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let f = paths.bookmarks_file();
        let text =
            toml::to_string_pretty(self).map_err(|e| ConfigError::Write(f.display().to_string(), e.to_string()))?;
        write_atomic(&f, text.as_bytes())
    }

    /// The bookmark of a folder, if it has one. Pairs do not count.
    pub fn at(&self, remote: &str, path: &str) -> Option<&Bookmark> {
        self.list.iter().find(|b| b.is_at(remote, path))
    }

    /// Check a name somebody typed. `except` is the position of the bookmark that is being renamed.
    pub fn check_name(&self, name: &str, except: Option<usize>) -> Result<String> {
        let name = name.trim();
        if name.is_empty() {
            return Err(ConfigError::Invalid("Give the bookmark a name.".into()));
        }
        let taken = |(n, b): (usize, &Bookmark)| Some(n) != except && b.name.to_lowercase() == name.to_lowercase();
        if self.list.iter().enumerate().any(taken) {
            return Err(ConfigError::Invalid(format!("There is already a bookmark named “{name}”.")));
        }
        Ok(name.to_string())
    }

    /// `base`, or `base 2`, `base 3` and so on if that is taken.
    pub fn unique_name(&self, base: &str) -> String {
        let free = |name: &String| self.check_name(name, None).is_ok();
        let base = if base.trim().is_empty() { "Bookmark" } else { base.trim() };
        std::iter::once(base.to_string())
            .chain((2..).map(|n| format!("{base} {n}")))
            .find(free)
            .unwrap_or_else(|| base.to_string())
    }

    /// Bookmark a folder.
    pub fn add(&mut self, name: &str, remote: &str, path: &str) -> Result<()> {
        self.add_bookmark(Bookmark {
            name: name.to_string(),
            remote: remote.to_string(),
            path: path.to_string(),
            ..Default::default()
        })
    }

    /// Add a bookmark for one folder or for a pair.
    pub fn add_bookmark(&mut self, mut new: Bookmark) -> Result<()> {
        if let Some(b) = self.list.iter().find(|b| b.same_folders(&new)) {
            let what = if new.left.is_some() { "These folders are" } else { "This folder is" };
            return Err(ConfigError::Invalid(format!("{what} already bookmarked as “{}”.", b.name)));
        }
        new.name = self.check_name(&new.name, None)?;
        self.list.push(new);
        Ok(())
    }

    /// Add bookmarks from another program. Folders that are bookmarked already
    /// are left out, and a name that is taken gets a number. Says how many were added.
    pub fn import(&mut self, new: Vec<Bookmark>) -> usize {
        let before = self.list.len();
        for mut b in new {
            b.name = self.unique_name(&b.name);
            // Refused only when the same folders are there already.
            let _ = self.add_bookmark(b);
        }
        self.list.len() - before
    }

    /// Forget this one bookmark.
    pub fn remove(&mut self, b: &Bookmark) {
        self.list.retain(|x| x != b);
    }

    pub fn remove_at(&mut self, remote: &str, path: &str) {
        self.list.retain(|b| !b.is_at(remote, path));
    }

    /// Forget every bookmark on a remote that was removed, pairs with one side on it included. Says how many there were.
    pub fn remove_remote(&mut self, remote: &str) -> usize {
        let before = self.list.len();
        self.list.retain(|b| !b.uses(remote));
        before - self.list.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmarks_are_kept_named_and_removed_with_their_remote() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let mut b = Bookmarks::load(&paths).unwrap();
        assert!(b.list.is_empty());
        b.add("Footage", "media", "raw/2026").unwrap();
        b.add(" Top ", "Media", "").unwrap();
        b.add("Footage here", "", "D:/Footage").unwrap();
        // One bookmark for a folder, and one folder for a name.
        assert!(b.add("Again", "MEDIA", "raw/2026").unwrap_err().to_string().contains("“Footage”"));
        assert!(b.add("footage", "media", "other").unwrap_err().to_string().contains("already a bookmark named"));
        assert!(b.add("  ", "media", "other").is_err());
        assert_eq!(b.unique_name("Footage"), "Footage 2");
        assert_eq!(b.unique_name("New"), "New");
        assert_eq!(b.check_name("FOOTAGE", Some(0)).unwrap(), "FOOTAGE", "its own name is free for it");
        b.save(&paths).unwrap();
        assert_eq!(Bookmarks::load(&paths).unwrap(), b);

        b.remove_at("media", "");
        assert_eq!(b.remove_remote("media"), 1);
        assert_eq!(b.list.len(), 1);
    }

    #[test]
    fn pairs_are_kept_beside_the_folders_they_are_made_of() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let pair = |name: &str, local: &str| Bookmark {
            name: name.into(),
            remote: "media".into(),
            path: "raw".into(),
            together: true,
            left: Some(Place { remote: String::new(), path: local.into() }),
            ..Default::default()
        };
        let mut b = Bookmarks::default();
        b.add("Raw", "media", "raw").unwrap();
        b.add_bookmark(pair("Both", "D:/raw")).unwrap();
        assert!(b.add_bookmark(pair("Again", "D:/raw")).unwrap_err().to_string().contains("“Both”"));
        // The same folder on the server with another one here is another pair.
        assert_eq!(b.import(vec![pair("Both", "D:/raw"), pair("Both", "E:/raw")]), 1);
        assert_eq!(b.list[2].name, "Both 2");
        b.save(&paths).unwrap();
        assert_eq!(Bookmarks::load(&paths).unwrap().list, b.list);

        // The folder's own bookmark is not the pair.
        b.remove_at("media", "raw");
        assert_eq!(b.list.len(), 2);
        assert!(b.at("media", "raw").is_none());
        let first = b.list[0].clone();
        b.remove(&first);
        assert_eq!(b.list.len(), 1);
        b.add_bookmark(Bookmark {
            name: "Swapped".into(),
            path: "E:/raw".into(),
            left: Some(Place { remote: "Media".into(), path: "raw".into() }),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(b.remove_remote("media"), 2, "whichever side it is on");
    }

    #[test]
    fn a_broken_file_is_reported_and_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        std::fs::create_dir_all(paths.bookmarks_file().parent().unwrap()).unwrap();
        std::fs::write(paths.bookmarks_file(), "[[bookmark]\nname=").unwrap();
        assert!(matches!(Bookmarks::load(&paths), Err(ConfigError::Parse(..))));
    }
}
