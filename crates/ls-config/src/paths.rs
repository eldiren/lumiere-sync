use std::path::PathBuf;

/// Where things live (spec §10). The journal is never placed in a cache
/// directory, because the OS may clear those.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// Everything lives in a folder of its own (`LSYNC_HOME`), apart from the user's files.
    pub separate: bool,
}

impl Paths {
    /// Standard per-OS locations, or everything under `$LSYNC_HOME` when set
    /// (portable installs and tests).
    pub fn discover() -> Self {
        if let Some(home) = std::env::var_os("LSYNC_HOME").filter(|h| !h.is_empty()) {
            return Self::under(PathBuf::from(home));
        }
        #[cfg(windows)]
        {
            let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
            let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
            if let (Some(r), Some(l)) = (roaming, local) {
                return Self {
                    config_dir: r.join("LumiereSync"),
                    state_dir: l.join("LumiereSync"),
                    cache_dir: l.join("LumiereSync").join("Cache"),
                    separate: false,
                };
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(b) = directories::BaseDirs::new() {
            let support = b.home_dir().join("Library/Application Support/LumiereSync");
            return Self {
                config_dir: support.clone(),
                // Journal beside configuration on macOS.
                state_dir: support,
                cache_dir: b.home_dir().join("Library/Caches/LumiereSync"),
                separate: false,
            };
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(b) = directories::BaseDirs::new() {
            let state = b.state_dir().map(PathBuf::from).unwrap_or_else(|| b.home_dir().join(".local/state"));
            return Self {
                config_dir: b.config_dir().join("lumiere-sync"),
                state_dir: state.join("lumiere-sync"),
                cache_dir: b.cache_dir().join("lumiere-sync"),
                separate: false,
            };
        }
        Self::under(std::env::temp_dir().join("lumiere-sync"))
    }

    pub fn under(root: PathBuf) -> Self {
        Self {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
            separate: true,
        }
    }

    pub fn settings_file(&self) -> PathBuf {
        self.config_dir.join("settings.toml")
    }
    pub fn remotes_file(&self) -> PathBuf {
        self.config_dir.join("remotes.toml")
    }
    pub fn bookmarks_file(&self) -> PathBuf {
        self.config_dir.join("bookmarks.toml")
    }
    pub fn jobs_file(&self) -> PathBuf {
        self.config_dir.join("jobs.toml")
    }
    pub fn journal_file(&self) -> PathBuf {
        self.state_dir.join("journal.sqlite")
    }
    /// Trusted SSH servers. Normally `None`: the list in `~/.ssh` is shared with `ssh`.
    pub fn known_hosts_file(&self) -> Option<PathBuf> {
        self.separate.then(|| self.config_dir.join("known_hosts"))
    }
    pub fn secrets_file(&self) -> PathBuf {
        self.config_dir.join("secrets.enc")
    }
    pub fn log_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }
    pub fn edit_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("edit")
    }
    /// Name of the single-instance socket / pipe (ARCH-5).
    pub fn ipc_name(&self) -> String {
        // Different LSYNC_HOME values get different instances.
        let mut h: u64 = 0xcbf29ce484222325;
        for b in self.state_dir.to_string_lossy().bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("lumiere-sync-{h:016x}")
    }
}
