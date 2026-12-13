//! A scripted file stager for tests: records stage and cleanup calls without spawning `ssh`.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, PoisonError};

use crate::stage::{FileStager, StagedFile};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct State {
    staged_requests: Vec<PathBuf>,
    cleaned: Vec<StagedFile>,
    next_results: VecDeque<io::Result<StagedFile>>,
    barrier: Option<Arc<Barrier>>,
    next_seq: u64,
}

/// Configurable stand-in for [`FileStager`]. Clones share recorded calls and scripted results.
#[derive(Clone, Default)]
pub struct FakeFileStager {
    state: Arc<Mutex<State>>,
}

impl FakeFileStager {
    /// Creates a stager that succeeds with synthetic remote paths under `/tmp/tapback-send.<n>/`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueues a scripted result for the next [`FileStager::stage`] call.
    #[must_use]
    pub fn push_result(self, result: io::Result<StagedFile>) -> Self {
        lock(&self.state).next_results.push_back(result);
        self
    }

    /// Waits on `barrier` during each [`FileStager::stage`] call before returning.
    #[must_use]
    pub fn barrier(self, barrier: Arc<Barrier>) -> Self {
        lock(&self.state).barrier = Some(barrier);
        self
    }

    /// Removes any configured barrier.
    pub fn clear_barrier(&self) {
        lock(&self.state).barrier = None;
    }

    /// Every local path passed to [`FileStager::stage`], oldest first.
    #[must_use]
    pub fn staged_requests(&self) -> Vec<PathBuf> {
        lock(&self.state).staged_requests.clone()
    }

    /// Every [`StagedFile`] passed to [`FileStager::cleanup`], oldest first.
    #[must_use]
    pub fn cleaned(&self) -> Vec<StagedFile> {
        lock(&self.state).cleaned.clone()
    }
}

impl FileStager for FakeFileStager {
    fn stage(&self, local_path: &Path) -> io::Result<StagedFile> {
        let (barrier, scripted, seq) = {
            let mut state = lock(&self.state);
            state.staged_requests.push(local_path.to_path_buf());
            state.next_seq += 1;
            (
                state.barrier.clone(),
                state.next_results.pop_front(),
                state.next_seq,
            )
        };
        if let Some(barrier) = barrier {
            barrier.wait();
        }
        if let Some(result) = scripted {
            return result;
        }
        let name = local_path.file_name().map_or_else(
            || "attachment".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        let dir = format!("/tmp/tapback-send.fake{seq}");
        Ok(StagedFile {
            remote_path: format!("{dir}/{name}"),
            cleanup_dir: Some(dir),
        })
    }

    fn cleanup(&self, staged: &StagedFile) {
        lock(&self.state).cleaned.push(staged.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_file_stager_records_stage_and_cleanup_calls() {
        let stager = FakeFileStager::new()
            .push_result(Err(io::Error::other("synthetic failure")))
            .barrier(Arc::new(Barrier::new(1)));
        assert!(stager.stage(Path::new("/tmp/a.png")).is_err());
        stager.clear_barrier();

        let result = stager.stage(Path::new("/tmp/b.png")).unwrap();
        assert_eq!(result.remote_path, "/tmp/tapback-send.fake2/b.png");
        assert_eq!(
            result.cleanup_dir.as_deref(),
            Some("/tmp/tapback-send.fake2")
        );
        stager.cleanup(&result);

        assert_eq!(
            stager.staged_requests(),
            vec![PathBuf::from("/tmp/a.png"), PathBuf::from("/tmp/b.png")]
        );
        assert_eq!(stager.cleaned(), vec![result]);
    }
}
