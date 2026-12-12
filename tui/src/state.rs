//! Small UI preferences persisted across runs under `$XDG_STATE_HOME/tapback/ui.toml`.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// The UI state file's name in the state directory, alongside `seen.toml`.
pub const UI_STATE_FILE: &str = "ui.toml";

/// Tells the temporary files of saves apart within one process.
static SAVES: AtomicU64 = AtomicU64::new(0);

/// Persisted UI toggles restored at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub known_only: bool,
}

impl UiState {
    /// Loads the state from `path`. A missing, unreadable, or malformed file falls back to
    /// defaults so startup never fails on a damaged preference file.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        Self::read(path).unwrap_or_default()
    }

    /// Reads the state from `path`, reporting why it could not be read.
    ///
    /// # Errors
    /// `NotFound` when there is no file, `InvalidData` when it is not valid TOML for `UiState`,
    /// and any other failure to read it.
    pub fn read(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        toml::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Writes the state atomically via a sibling temporary file and rename.
    ///
    /// # Errors
    /// Any failure to create the directory, write the temporary file, or rename it into place.
    pub fn save(self, path: &Path) -> io::Result<()> {
        let text =
            toml::to_string(&self).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
        if let Some(dir) = dir {
            std::fs::create_dir_all(dir)?;
        }
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        let n = SAVES.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".{}.{n}.tmp", std::process::id()));
        let tmp = path.with_file_name(name);
        if let Err(e) = write_private(&tmp, &text).and_then(|()| std::fs::rename(&tmp, path)) {
            // Best effort: the error that matters is the one being returned.
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }
}

/// Creates `path` readable by this user alone and writes `text` to it.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_corrupt_files_load_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_STATE_FILE);

        assert_eq!(UiState::load(&path), UiState { known_only: false });
        assert_eq!(
            UiState::read(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        std::fs::write(&path, "known_only = [not toml\u{0}").unwrap();
        assert_eq!(UiState::load(&path), UiState { known_only: false });
        assert_eq!(
            UiState::read(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        std::fs::write(&path, "known_only = \"yes\"\n").unwrap();
        assert_eq!(UiState::load(&path), UiState { known_only: false });
        assert_eq!(
            UiState::read(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn save_and_load_roundtrip_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(UI_STATE_FILE);

        let on = UiState { known_only: true };
        on.save(&path).unwrap();
        assert_eq!(UiState::load(&path), on);
        assert_eq!(UiState::read(&path).unwrap(), on);

        let off = UiState { known_only: false };
        off.save(&path).unwrap();
        assert_eq!(UiState::load(&path), off);

        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, [UI_STATE_FILE]);
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_STATE_FILE);
        UiState { known_only: true }.save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn save_error_cleans_up_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // Target is a directory so rename fails after writing the sibling temp file.
        let target = dir.path().join(UI_STATE_FILE);
        std::fs::create_dir(&target).unwrap();
        assert!(UiState { known_only: true }.save(&target).is_err());
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, [UI_STATE_FILE]);
    }
}
