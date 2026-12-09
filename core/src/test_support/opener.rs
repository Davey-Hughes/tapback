//! Openers for tests: none of them starts a viewer.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::attach::Opener;

/// Opens nothing and reports success.
pub struct NoOpener;

impl Opener for NoOpener {
    fn open(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }
}

/// Records each path it is asked to open and reports success. Clones share the record, so a
/// test keeps one while the session holds another.
#[derive(Clone, Default)]
pub struct RecordingOpener {
    opened: Arc<Mutex<Vec<PathBuf>>>,
}

impl RecordingOpener {
    /// Every path asked for so far, oldest first.
    #[must_use]
    pub fn opened(&self) -> Vec<PathBuf> {
        self.opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Opener for RecordingOpener {
    fn open(&self, path: &Path) -> io::Result<()> {
        self.opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.to_owned());
        Ok(())
    }
}
