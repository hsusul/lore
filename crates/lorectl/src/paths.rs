//! Where the Lore archive lives on disk, and environment directory lookups.
//!
//! The archive directory resolves from an explicit `--archive`, then
//! [`ARCHIVE_DIR_ENV`], then `dirs::data_dir()` joined with [`APP_IDENTIFIER`],
//! the directory Tauri's `app_data_dir()` names for existing desktop installs.
//! Resolution never creates anything.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

const APP_IDENTIFIER: &str = "dev.lore.app";

pub const ARCHIVE_DIR_ENV: &str = "LORE_ARCHIVE_DIR";

/// Content-free: never embeds a user path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("archive path override must be absolute")]
    RelativeOverride,
    #[error("LORE_ARCHIVE_DIR must be an absolute path")]
    RelativeEnvOverride,
    #[error("could not determine the user data directory")]
    UnknownDataDir,
}

pub fn archive_dir(explicit: Option<&Path>) -> Result<PathBuf, PathError> {
    let env_override = std::env::var_os(ARCHIVE_DIR_ENV);
    resolve(explicit, env_override.as_deref(), dirs::data_dir())
}

/// The directory the environment variable `name` names, or `None` when it is
/// unset or empty. An empty value counts as unset, so `CLAUDE_CONFIG_DIR=`
/// falls back to the home default instead of the working directory.
#[must_use]
pub fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn resolve(
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
    data_dir: Option<PathBuf>,
) -> Result<PathBuf, PathError> {
    if let Some(path) = explicit {
        return if path.is_absolute() {
            Ok(path.to_path_buf())
        } else {
            Err(PathError::RelativeOverride)
        };
    }
    if let Some(value) = env_override.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(value);
        return if path.is_absolute() {
            Ok(path)
        } else {
            Err(PathError::RelativeEnvOverride)
        };
    }
    data_dir
        .map(|dir| dir.join(APP_IDENTIFIER))
        .ok_or(PathError::UnknownDataDir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> Option<PathBuf> {
        Some(PathBuf::from("/data"))
    }

    #[test]
    fn explicit_then_env_then_platform_default() {
        let env = Some(OsStr::new("/from-env"));
        assert_eq!(
            resolve(Some(Path::new("/explicit")), env, data()),
            Ok(PathBuf::from("/explicit"))
        );
        assert_eq!(resolve(None, env, data()), Ok(PathBuf::from("/from-env")));
        let default = Ok(PathBuf::from("/data/dev.lore.app"));
        assert_eq!(resolve(None, None, data()), default);
        assert_eq!(resolve(None, Some(OsStr::new("")), data()), default);
    }

    #[test]
    fn relative_overrides_and_a_missing_data_dir_are_errors() {
        assert_eq!(
            resolve(Some(Path::new("relative")), None, data()),
            Err(PathError::RelativeOverride)
        );
        assert_eq!(
            resolve(None, Some(OsStr::new("./archive")), data()),
            Err(PathError::RelativeEnvOverride)
        );
        assert_eq!(resolve(None, None, None), Err(PathError::UnknownDataDir));
    }
}
