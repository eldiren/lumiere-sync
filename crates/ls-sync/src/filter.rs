//! Include / exclude filters (SYNC-12).

use crate::error::{Result, SyncError};
use crate::model::Filters;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

struct Patterns {
    /// Match files and folders.
    any: GlobSet,
    /// Patterns written with a trailing `/`: folders only.
    dirs: GlobSet,
}

impl Patterns {
    fn build(list: &[String]) -> Result<Self> {
        let mut any = GlobSetBuilder::new();
        let mut dirs = GlobSetBuilder::new();
        for raw in list {
            let p = raw.trim().replace('\\', "/");
            let dir_only = p.ends_with('/');
            let p = p.trim_matches('/');
            if p.is_empty() {
                continue;
            }
            let glob = GlobBuilder::new(p)
                .literal_separator(false)
                .case_insensitive(true)
                .backslash_escape(false)
                .build()
                .map_err(|e| SyncError::Config(format!("The filter \"{raw}\" is not a valid pattern: {}", e.kind())))?;
            if dir_only {
                dirs.add(glob);
            } else {
                any.add(glob);
            }
        }
        let fail = |e: globset::Error| SyncError::Config(format!("The filters could not be used: {e}"));
        Ok(Self { any: any.build().map_err(fail)?, dirs: dirs.build().map_err(fail)? })
    }
    fn file(&self, rel: &str) -> bool {
        self.any.is_match(rel)
    }
    fn dir(&self, rel: &str) -> bool {
        self.any.is_match(rel) || self.dirs.is_match(rel)
    }
}

/// What the filters say about a folder, inherited by everything inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DirVerdict {
    /// The folder or one of its parents matches an exclude pattern.
    pub excluded: bool,
    /// The folder or one of its parents matches an include pattern.
    pub included: bool,
}

/// Filters compiled for fast matching. Also usable on its own for the live
/// preview of what a set of filters matches.
pub struct FilterSet {
    include: Option<Patterns>,
    exclude: Patterns,
    min_size: Option<u64>,
    max_size: Option<u64>,
    newer_ms: Option<i64>,
    older_ms: Option<i64>,
}

impl FilterSet {
    /// `now_ms` anchors "days ago" rules.
    pub fn compile(f: &Filters, now_ms: i64) -> Result<Self> {
        let everything = f.include.is_empty() || f.include.iter().any(|p| matches!(p.trim(), "*" | "**" | "*/" | ""));
        Ok(Self {
            include: if everything { None } else { Some(Patterns::build(&f.include)?) },
            exclude: Patterns::build(&f.exclude)?,
            min_size: f.min_size,
            max_size: f.max_size,
            newer_ms: f.newer_than.map(|t| t.resolve(now_ms)),
            older_ms: f.older_than.map(|t| t.resolve(now_ms)),
        })
    }

    /// True when nothing is filtered out.
    pub fn is_open(&self) -> bool {
        self.include.is_none()
            && self.exclude.any.is_empty()
            && self.exclude.dirs.is_empty()
            && self.min_size.is_none()
            && self.max_size.is_none()
            && self.newer_ms.is_none()
            && self.older_ms.is_none()
    }

    /// Verdict for the folder `rel`, given its parent's verdict.
    pub fn dir_verdict(&self, parent: DirVerdict, rel: &str) -> DirVerdict {
        DirVerdict {
            excluded: parent.excluded || self.exclude.dir(rel),
            included: parent.included || self.include.as_ref().is_some_and(|i| i.dir(rel)),
        }
    }

    /// Is a folder itself part of the comparison (as opposed to merely being walked)?
    pub fn dir_listed(&self, verdict: DirVerdict) -> bool {
        !verdict.excluded && (self.include.is_none() || verdict.included)
    }

    pub fn file_passes(&self, parent: DirVerdict, rel: &str, size: u64, mtime_ms: Option<i64>) -> bool {
        if parent.excluded || self.exclude.file(rel) {
            return false;
        }
        if let Some(inc) = &self.include
            && !parent.included
            && !inc.file(rel)
        {
            return false;
        }
        if self.min_size.is_some_and(|m| size < m) || self.max_size.is_some_and(|m| size > m) {
            return false;
        }
        if let Some(t) = mtime_ms
            && (self.newer_ms.is_some_and(|n| t < n) || self.older_ms.is_some_and(|o| t > o))
        {
            return false;
        }
        true
    }

    /// Stand-alone check of one path, for previews (walks the parents itself).
    pub fn matches(&self, rel: &str, is_dir: bool, size: u64, mtime_ms: Option<i64>) -> bool {
        let rel = rel.trim_matches('/');
        let mut verdict = DirVerdict::default();
        for (i, _) in rel.match_indices('/') {
            verdict = self.dir_verdict(verdict, &rel[..i]);
        }
        if is_dir {
            self.dir_listed(self.dir_verdict(verdict, rel))
        } else {
            self.file_passes(verdict, rel, size, mtime_ms)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TimeRule;

    fn set(inc: &[&str], exc: &[&str]) -> FilterSet {
        let f = Filters {
            include: inc.iter().map(|s| s.to_string()).collect(),
            exclude: exc.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        FilterSet::compile(&f, 0).unwrap()
    }

    #[test]
    fn globs() {
        let f = set(&[], &["*.tmp", "\\cache\\", "*/thumbs.db", "notes"]);
        assert!(!f.matches("a/b/x.TMP", false, 1, None));
        assert!(f.matches("a/b/x.txt", false, 1, None));
        assert!(!f.matches("cache/deep/file.txt", false, 1, None), "a folder pattern covers its contents");
        assert!(!f.matches("cache", true, 0, None));
        assert!(f.matches("cache", false, 0, None), "a trailing slash means folders only");
        assert!(!f.matches("x/Thumbs.db", false, 1, None));
        assert!(f.matches("thumbs.db", false, 1, None));
        assert!(!f.matches("notes/a.txt", false, 1, None));
        assert!(f.matches("sub/notes/a.txt", false, 1, None), "patterns are anchored at the root");
        assert!(set(&[], &[]).is_open());
    }

    #[test]
    fn includes() {
        let f = set(&["*.jpg", "docs/"], &["docs/private/"]);
        assert!(f.matches("a/b.jpg", false, 1, None));
        assert!(!f.matches("a/b.png", false, 1, None));
        assert!(f.matches("docs/x/readme.md", false, 1, None));
        assert!(!f.matches("docs/private/key", false, 1, None));
        assert!(f.matches("docs", true, 0, None));
        assert!(!f.matches("a", true, 0, None), "folders outside the include list are walked, not listed");
        assert!(set(&["*"], &[]).matches("anything", true, 0, None));
    }

    #[test]
    fn size_and_date() {
        let f = Filters {
            min_size: Some(10),
            max_size: Some(100),
            newer_than: Some(TimeRule::Days(1)),
            older_than: Some(TimeRule::UnixMs(1_000_000_000 - 1000)),
            ..Default::default()
        };
        let now = 1_000_000_000;
        let f = FilterSet::compile(&f, now).unwrap();
        let recent = Some(now - 86_400_000 + 5);
        assert!(f.matches("a", false, 10, recent));
        assert!(!f.matches("a", false, 9, recent));
        assert!(!f.matches("a", false, 101, recent));
        assert!(!f.matches("a", false, 50, Some(now - 86_400_001)), "too old");
        assert!(!f.matches("a", false, 50, Some(now)), "too new");
        assert!(f.matches("a", false, 50, None), "an unknown time is not filtered out");
        assert!(FilterSet::compile(&Filters { include: vec!["[".into()], ..Default::default() }, 0).is_err());
    }
}
