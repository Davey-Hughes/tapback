//! When each chat was last seen in tapback, kept in `seen.toml` so every window and every run
//! agrees on which chats still show an unread dot.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Tells the temporary files of saves apart within one process.
static SAVES: AtomicU64 = AtomicU64::new(0);

/// When each chat was last seen in tapback, by chat GUID.
///
/// A time rather than a message id: `chats.list` gives a chat's last message time and no id.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SeenMap(BTreeMap<String, Timestamp>);

/// The file's shape: one `[seen]` table of GUID to RFC 3339 time. The GUIDs hold `;` and `+`,
/// so the toml crate writes them as quoted keys.
#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    seen: SeenMap,
}

impl SeenMap {
    /// The map in the file. A missing, unreadable or garbled file is an empty map: the worst
    /// outcome is a dot that a later view clears again, which beats refusing to start.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        Self::read(path).unwrap_or_default()
    }

    /// The map in the file, or why it could not be read.
    ///
    /// # Errors
    /// `NotFound` when there is no file, `InvalidData` when it holds no seen map, and any other
    /// failure to read it.
    pub fn read(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let file: File =
            toml::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(file.seen)
    }

    /// When the chat was last seen.
    #[must_use]
    pub fn get(&self, guid: &str) -> Option<Timestamp> {
        self.0.get(guid).copied()
    }

    /// Records a sighting; an earlier time than the one held changes nothing, so a chat never
    /// goes back to unread. Whether the map changed.
    pub fn record(&mut self, guid: &str, at: Timestamp) -> bool {
        match self.0.get_mut(guid) {
            Some(held) if *held >= at => false,
            Some(held) => {
                *held = at;
                true
            }
            None => {
                self.0.insert(guid.to_owned(), at);
                true
            }
        }
    }

    /// Takes the later time of each chat. Whether the map changed.
    pub fn merge(&mut self, other: &SeenMap) -> bool {
        let mut changed = false;
        for (guid, at) in &other.0 {
            changed |= self.record(guid, *at);
        }
        changed
    }

    /// Writes the map to `path`, keeping whatever another window saved since this one loaded.
    ///
    /// The file is written beside the target under a name with this process's id and a counter,
    /// then renamed over it: a rename is atomic, and a name shared by two saves at once could have
    /// one rename the other's half-written file into place. The file is private because the GUIDs
    /// hold contacts' handles.
    ///
    /// # Errors
    /// Any failure to create the directory, write the temporary file or rename it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut merged = Self::load(path);
        merged.merge(self);
        let text = toml::to_string(&File { seen: merged })
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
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

    fn at(time: &str) -> Timestamp {
        time.parse().unwrap()
    }

    fn map(entries: &[(&str, &str)]) -> SeenMap {
        let mut map = SeenMap::default();
        for (guid, time) in entries {
            map.record(guid, at(time));
        }
        map
    }

    #[test]
    fn save_merges_with_other_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("seen.toml");
        map(&[
            ("iMessage;-;+15555550101", "2026-12-09T12:00:00Z"),
            ("iMessage;-;+15555550102", "2026-12-09T10:00:00Z"),
        ])
        .save(&path)
        .unwrap();
        map(&[
            ("iMessage;-;+15555550101", "2026-12-09T11:00:00Z"),
            ("iMessage;-;+15555550102", "2026-12-09T13:00:00Z"),
            ("iMessage;-;+15555550103", "2026-12-09T09:00:00Z"),
        ])
        .save(&path)
        .unwrap();

        let loaded = SeenMap::load(&path);
        assert_eq!(
            loaded,
            map(&[
                ("iMessage;-;+15555550101", "2026-12-09T12:00:00Z"),
                ("iMessage;-;+15555550102", "2026-12-09T13:00:00Z"),
                ("iMessage;-;+15555550103", "2026-12-09T09:00:00Z"),
            ])
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[seen]"), "{text}");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, ["seen.toml"]);
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.toml");
        map(&[("a", "2026-12-09T12:00:00Z")]).save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn read_says_why_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.toml");
        assert_eq!(
            SeenMap::read(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        std::fs::write(&path, "[seen\nnot toml at all").unwrap();
        assert_eq!(
            SeenMap::read(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let saved = map(&[("a", "2026-12-09T12:00:00Z")]);
        saved.save(&path).unwrap();
        assert_eq!(SeenMap::read(&path).unwrap(), saved);
    }

    #[test]
    fn garbage_file_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.toml");
        assert_eq!(SeenMap::load(&path), SeenMap::default(), "missing");
        std::fs::write(&path, "[seen\nnot toml at all \u{0}").unwrap();
        assert_eq!(SeenMap::load(&path), SeenMap::default(), "garbled");
        std::fs::write(&path, "[seen]\n\"a\" = \"not a time\"\n").unwrap();
        assert_eq!(SeenMap::load(&path), SeenMap::default(), "bad time");
    }

    #[test]
    fn merge_keeps_the_later_time_and_reports_change() {
        let mut held = map(&[("a", "2026-12-09T12:00:00Z")]);
        assert!(!held.merge(&map(&[("a", "2026-12-09T11:00:00Z")])));
        assert!(held.merge(&map(&[
            ("a", "2026-12-09T13:00:00Z"),
            ("b", "2026-12-09T08:00:00Z")
        ])));
        assert_eq!(held.get("a"), Some(at("2026-12-09T13:00:00Z")));
        assert_eq!(held.get("b"), Some(at("2026-12-09T08:00:00Z")));
    }
}
