use crate::{ConfigError, Paths, Result, write_atomic};
use serde::{Deserialize, Serialize};

pub const SETTINGS_VERSION: u32 = 1;

/// UI-19: follow the OS by default; Light and Dark override it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl std::str::FromStr for Appearance {
    type Err = ConfigError;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "system" | "auto" => Ok(Self::System),
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            other => Err(ConfigError::Invalid(format!("appearance must be system, light or dark (got {other})"))),
        }
    }
}
impl std::fmt::Display for Appearance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerifySetting {
    #[default]
    Auto,
    Fast,
    ReadBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictSetting {
    #[default]
    Ask,
    Overwrite,
    OverwriteIfNewer,
    OverwriteIfSizeDiffers,
    Resume,
    Rename,
    Skip,
}

/// XFER-21: one row of the weekly bandwidth schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitRule {
    /// 0 = Monday … 6 = Sunday.
    pub days: Vec<u8>,
    /// Minutes after local midnight, start inclusive, end exclusive.
    pub from_min: u16,
    pub to_min: u16,
    /// Bytes per second, 0 = unlimited.
    pub down_bps: u64,
    pub up_bps: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferSettings {
    /// XFER-5 ceiling per file (max 32).
    pub max_connections_per_file: usize,
    pub initial_connections: usize,
    /// XFER-12: SSH connections for one large SFTP file.
    pub sftp_connections: usize,
    /// §5.1: files larger than this are segmented.
    pub segment_threshold_mib: u64,
    /// XFER-22: lanes.
    pub parallel_large_files: usize,
    pub parallel_small_files: usize,
    pub verify: VerifySetting,
    pub conflict: ConflictSetting,
    /// XFER-24.
    pub retries: u32,
    /// XFER-23.
    pub memory_mib: u64,
    /// XFER-21: 0 = unlimited.
    pub limit_down_bps: u64,
    pub limit_up_bps: u64,
    pub schedule: Vec<LimitRule>,
    /// SAFE-1 opt-out for destinations that reject temp names.
    pub direct_write: bool,
    pub preserve_mtime: bool,
    /// HTTP/3 trial (XFER-11).
    pub try_http3: bool,
}

impl Default for TransferSettings {
    fn default() -> Self {
        Self {
            max_connections_per_file: 16,
            initial_connections: 4,
            sftp_connections: 4,
            segment_threshold_mib: 16,
            parallel_large_files: 2,
            parallel_small_files: 8,
            verify: VerifySetting::Auto,
            conflict: ConflictSetting::Ask,
            retries: 5,
            memory_mib: 512,
            limit_down_bps: 0,
            limit_up_bps: 0,
            schedule: vec![],
            direct_write: false,
            preserve_mtime: true,
            try_http3: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    pub name: String,
    pub extensions: Vec<String>,
    /// Folder for this category; empty = the default download folder.
    #[serde(default)]
    pub dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadSettings {
    /// Empty = the OS Downloads folder.
    pub dir: String,
    pub categories: Vec<Category>,
    /// UI-10: off by default.
    pub clipboard_watch: bool,
    /// UI-12: capture rules used by the browser extension.
    pub capture_extensions: Vec<String>,
    pub capture_min_size_kib: u64,
    pub capture_excluded_sites: Vec<String>,
}

impl Default for DownloadSettings {
    fn default() -> Self {
        let cat = |n: &str, e: &[&str]| Category {
            name: n.into(),
            extensions: e.iter().map(|s| s.to_string()).collect(),
            dir: String::new(),
        };
        Self {
            dir: String::new(),
            categories: vec![
                cat("Video", &["mp4", "mkv", "mov", "avi", "webm", "ts", "m4v"]),
                cat("Audio", &["mp3", "flac", "wav", "m4a", "ogg", "opus"]),
                cat("Documents", &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "epub"]),
                cat("Archives", &["zip", "7z", "rar", "tar", "gz", "bz2", "xz", "zst"]),
                cat("Programs", &["exe", "msi", "dmg", "pkg", "deb", "rpm", "appimage"]),
                cat("Images", &["jpg", "jpeg", "png", "gif", "webp", "svg", "heic", "tif", "tiff"]),
            ],
            clipboard_watch: false,
            capture_extensions: [
                "zip", "7z", "rar", "exe", "msi", "dmg", "iso", "mp4", "mkv", "mov", "mp3", "flac", "pdf", "gz", "xz",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            capture_min_size_kib: 1024,
            capture_excluded_sites: vec![],
        }
    }
}

impl DownloadSettings {
    pub fn default_dir(&self) -> std::path::PathBuf {
        if !self.dir.is_empty() {
            return self.dir.clone().into();
        }
        directories::UserDirs::new()
            .and_then(|u| u.download_dir().map(|d| d.to_path_buf()))
            .unwrap_or_else(std::env::temp_dir)
    }
    pub fn category_for(&self, file_name: &str) -> Option<&Category> {
        let ext = file_name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
        self.categories.iter().find(|c| c.extensions.iter().any(|e| e.eq_ignore_ascii_case(&ext)))
    }
    /// Folder a download with this name should go to (UI-11).
    pub fn dir_for(&self, file_name: &str) -> std::path::PathBuf {
        match self.category_for(file_name) {
            Some(c) if !c.dir.is_empty() => c.dir.clone().into(),
            _ => self.default_dir(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncSettings {
    /// SYNC-8.
    pub delete_guard_percent: u8,
    pub delete_guard_count: u64,
    /// SYNC-3.
    pub time_tolerance_secs: u32,
    pub ignore_one_hour_shift: bool,
}

impl Default for SyncSettings {
    fn default() -> Self {
        Self {
            delete_guard_percent: 50,
            delete_guard_count: 1000,
            time_tolerance_secs: 2,
            ignore_one_hour_shift: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub appearance: Appearance,
    pub notifications: bool,
    /// UI-18.
    pub prevent_sleep: bool,
    pub close_to_tray: bool,
    /// REN-10.
    pub confirm_emulated_over: u64,
    pub show_hidden: bool,
    /// Stronger borders and text contrast, whatever the appearance (UI-17).
    pub high_contrast: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            notifications: true,
            prevent_sleep: true,
            close_to_tray: false,
            confirm_emulated_over: 1000,
            show_hidden: false,
            high_contrast: false,
        }
    }
}

/// SEC-6: no telemetry exists. These two are the only network-touching options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacySettings {
    pub check_for_updates: bool,
    pub crash_reports: bool,
}

impl Default for PrivacySettings {
    fn default() -> Self {
        Self { check_for_updates: true, crash_reports: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub ui: UiSettings,
    pub transfers: TransferSettings,
    pub downloads: DownloadSettings,
    pub sync: SyncSettings,
    pub privacy: PrivacySettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            ui: Default::default(),
            transfers: Default::default(),
            downloads: Default::default(),
            sync: Default::default(),
            privacy: Default::default(),
        }
    }
}

impl Settings {
    pub fn load(paths: &Paths) -> Result<Self> {
        let f = paths.settings_file();
        let shown = f.display().to_string();
        let text = match std::fs::read_to_string(&f) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(ConfigError::Read(shown, e.to_string())),
        };
        let mut s: Settings = toml::from_str(&text).map_err(|e| ConfigError::Parse(shown.clone(), e.to_string()))?;
        if s.version > SETTINGS_VERSION {
            return Err(ConfigError::Invalid(format!(
                "{shown} was written by a newer version of Lumiere Sync (format {}, this build understands {SETTINGS_VERSION})",
                s.version
            )));
        }
        s.migrate();
        s.clamp();
        Ok(s)
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let text = toml::to_string_pretty(self)
            .map_err(|e| ConfigError::Write(paths.settings_file().display().to_string(), e.to_string()))?;
        write_atomic(&paths.settings_file(), text.as_bytes())
    }

    fn migrate(&mut self) {
        // Version 1 is the first format; future migrations go here.
        self.version = SETTINGS_VERSION;
    }

    /// Keep hand-edited values inside what the engine supports.
    pub fn clamp(&mut self) {
        let t = &mut self.transfers;
        t.max_connections_per_file = t.max_connections_per_file.clamp(1, 32);
        t.initial_connections = t.initial_connections.clamp(1, t.max_connections_per_file);
        t.sftp_connections = t.sftp_connections.clamp(1, 16);
        t.segment_threshold_mib = t.segment_threshold_mib.clamp(1, 1 << 20);
        t.parallel_large_files = t.parallel_large_files.clamp(1, 16);
        t.parallel_small_files = t.parallel_small_files.clamp(1, 64);
        t.retries = t.retries.min(50);
        t.memory_mib = t.memory_mib.clamp(64, 16384);
        self.sync.delete_guard_percent = self.sync.delete_guard_percent.min(100);
    }

    /// Set one value by dotted key, as used by `lsync config set` (UI-22).
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        let mut doc = toml::Value::try_from(&*self).map_err(|e| ConfigError::Invalid(e.to_string()))?;
        let key = if key == "appearance" { "ui.appearance" } else { key };
        let parts: Vec<&str> = key.split('.').collect();
        let mut cur = &mut doc;
        for (i, p) in parts.iter().enumerate() {
            let table = cur.as_table_mut().ok_or_else(|| ConfigError::Invalid(format!("unknown setting: {key}")))?;
            if i + 1 == parts.len() {
                let old = table.get(*p).ok_or_else(|| ConfigError::Invalid(format!("unknown setting: {key}")))?;
                let new = match old {
                    toml::Value::Boolean(_) => toml::Value::Boolean(match value.to_ascii_lowercase().as_str() {
                        "true" | "on" | "yes" | "1" => true,
                        "false" | "off" | "no" | "0" => false,
                        _ => return Err(ConfigError::Invalid(format!("{key} must be true or false"))),
                    }),
                    toml::Value::Integer(_) => toml::Value::Integer(
                        parse_size(value).ok_or_else(|| ConfigError::Invalid(format!("{key} must be a number")))?
                            as i64,
                    ),
                    toml::Value::String(_) => toml::Value::String(value.to_string()),
                    _ => {
                        return Err(ConfigError::Invalid(format!(
                            "{key} cannot be set from the command line; edit settings.toml"
                        )));
                    }
                };
                table.insert(p.to_string(), new);
                break;
            }
            cur = table.get_mut(*p).ok_or_else(|| ConfigError::Invalid(format!("unknown setting: {key}")))?;
        }
        let mut next: Settings =
            doc.try_into().map_err(|e: toml::de::Error| ConfigError::Invalid(format!("{key}: {}", e.message())))?;
        next.clamp();
        *self = next;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let doc = toml::Value::try_from(self).ok()?;
        let key = if key == "appearance" { "ui.appearance" } else { key };
        let mut cur = &doc;
        for p in key.split('.') {
            cur = cur.get(p)?;
        }
        Some(match cur {
            toml::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    }

    /// The bandwidth limits in force at a local weekday/minute (XFER-21).
    pub fn limits_at(&self, weekday_mon0: u8, minute_of_day: u16) -> (u64, u64) {
        for r in &self.transfers.schedule {
            let in_time = if r.from_min <= r.to_min {
                (r.from_min..r.to_min).contains(&minute_of_day)
            } else {
                minute_of_day >= r.from_min || minute_of_day < r.to_min
            };
            if r.days.contains(&weekday_mon0) && in_time {
                return (r.down_bps, r.up_bps);
            }
        }
        (self.transfers.limit_down_bps, self.transfers.limit_up_bps)
    }
}

/// Parse `20M`, `512k`, `1.5G`, `300` into a number (binary multiples).
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult =
        match unit.trim().to_ascii_lowercase().trim_end_matches("ib").trim_end_matches('b').trim_end_matches("/s") {
            "" => 1u64,
            "k" => 1 << 10,
            "m" => 1 << 20,
            "g" => 1 << 30,
            "t" => 1 << 40,
            _ => return None,
        };
    Some((n * mult as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_and_tolerate_missing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let s = Settings::load(&paths).unwrap();
        assert_eq!(s, Settings::default());
        assert_eq!(s.ui.appearance, Appearance::System);
        s.save(&paths).unwrap();
        assert_eq!(Settings::load(&paths).unwrap(), s);
        std::fs::write(paths.settings_file(), "version = 1\n[ui]\nappearance = \"dark\"\n").unwrap();
        let s = Settings::load(&paths).unwrap();
        assert_eq!(s.ui.appearance, Appearance::Dark);
        assert_eq!(s.transfers.max_connections_per_file, 16);
    }

    #[test]
    fn newer_format_is_refused_not_mangled() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(paths.settings_file(), "version = 99\n").unwrap();
        assert!(Settings::load(&paths).is_err());
    }

    #[test]
    fn set_by_key() {
        let mut s = Settings::default();
        s.set("appearance", "dark").unwrap();
        assert_eq!(s.ui.appearance, Appearance::Dark);
        assert_eq!(s.get("appearance").unwrap(), "dark");
        s.set("transfers.limit_down_bps", "20M").unwrap();
        assert_eq!(s.transfers.limit_down_bps, 20 << 20);
        s.set("transfers.max_connections_per_file", "500").unwrap();
        assert_eq!(s.transfers.max_connections_per_file, 32, "clamped to the supported maximum");
        s.set("downloads.clipboard_watch", "on").unwrap();
        assert!(s.downloads.clipboard_watch);
        assert!(s.set("appearance", "purple").is_err());
        assert!(s.set("nope.nothing", "1").is_err());
        assert_eq!(s.ui.appearance, Appearance::Dark, "a failed set changes nothing");
    }

    #[test]
    fn high_contrast_is_off_by_default_and_can_be_set() {
        let mut s = Settings::default();
        assert!(!s.ui.high_contrast);
        assert_eq!(s.get("ui.high_contrast").as_deref(), Some("false"));
        s.set("ui.high_contrast", "on").unwrap();
        assert!(s.ui.high_contrast);
        assert_eq!(s.get("ui.high_contrast").as_deref(), Some("true"));
        assert!(s.set("ui.high_contrast", "very").is_err());
        // It is saved and read back.
        let text = toml::to_string_pretty(&s).unwrap();
        assert!(text.contains("high_contrast = true"), "{text}");
        assert!(toml::from_str::<Settings>(&text).unwrap().ui.high_contrast);
        // A settings file written before the option existed still reads, with the option off.
        let old = toml::to_string_pretty(&Settings::default()).unwrap().replace("high_contrast = false\n", "");
        assert!(!old.contains("high_contrast"));
        let read: Settings = toml::from_str(&old).unwrap();
        assert!(!read.ui.high_contrast);
        assert_eq!(read, Settings::default());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("20M"), Some(20 << 20));
        assert_eq!(parse_size("1.5G"), Some(3 << 29));
        assert_eq!(parse_size("512k"), Some(512 << 10));
        assert_eq!(parse_size("300"), Some(300));
        assert_eq!(parse_size("10MiB"), Some(10 << 20));
        assert_eq!(parse_size("fast"), None);
    }

    #[test]
    fn schedule_overrides_base_limit() {
        let mut s = Settings::default();
        s.transfers.limit_down_bps = 100;
        s.transfers.schedule.push(LimitRule {
            days: vec![0, 1, 2, 3, 4],
            from_min: 9 * 60,
            to_min: 17 * 60,
            down_bps: 10,
            up_bps: 5,
        });
        s.transfers.schedule.push(LimitRule { days: vec![5], from_min: 23 * 60, to_min: 60, down_bps: 1, up_bps: 1 });
        assert_eq!(s.limits_at(0, 10 * 60), (10, 5));
        assert_eq!(s.limits_at(0, 18 * 60), (100, 0));
        assert_eq!(s.limits_at(6, 10 * 60), (100, 0));
        assert_eq!(s.limits_at(5, 23 * 60 + 30), (1, 1), "rule wrapping past midnight");
    }

    #[test]
    fn categories() {
        let d = DownloadSettings::default();
        assert_eq!(d.category_for("Movie.MKV").unwrap().name, "Video");
        assert!(d.category_for("noext").is_none());
    }
}
