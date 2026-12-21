//! Configuration (spec §10): human-readable TOML with a version number,
//! per-OS locations, and credentials kept out of the files (SEC-1).

mod bookmarks;
mod paths;
mod remotes;
mod secrets;
mod settings;

pub use bookmarks::{Bookmark, Bookmarks, Place};
pub use paths::Paths;
pub use remotes::*;
pub use secrets::*;
pub use settings::*;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {0}: {1}")]
    Read(String, String),
    #[error("cannot write {0}: {1}")]
    Write(String, String),
    #[error("{0} is not valid: {1}")]
    Parse(String, String),
    #[error("{0}")]
    Invalid(String),
    #[error("secret storage: {0}")]
    Secret(String),
}

pub type Result<T> = std::result::Result<T, ConfigError>;

/// Write a file atomically: temp file in the same folder, then rename.
pub(crate) fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<()> {
    let shown = path.display().to_string();
    let dir = path.parent().ok_or_else(|| ConfigError::Write(shown.clone(), "no parent folder".into()))?;
    std::fs::create_dir_all(dir).map_err(|e| ConfigError::Write(shown.clone(), e.to_string()))?;
    let tmp =
        dir.join(format!(".{}.tmp{}", path.file_name().and_then(|n| n.to_str()).unwrap_or("cfg"), std::process::id()));
    std::fs::write(&tmp, data).map_err(|e| ConfigError::Write(shown.clone(), e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        ConfigError::Write(shown, e.to_string())
    })
}
