//! Cache pruning and access-time tracking for downloaded attachments and previews.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::CacheConfig;

const SECS_PER_DAY: u64 = 86_400;
/// Unfinished `.part` files older than one day come from interrupted transfers and are safe to
/// sweep; newer ones may belong to active downloads.
const PART_MAX_AGE: Duration = Duration::from_secs(SECS_PER_DAY);
const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Counts of entries removed during a [`prune`] pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneReport {
    /// Stale `.part` files removed.
    pub part_removed: usize,
    /// Finished files removed because they exceeded `max_age_days`.
    pub expired_removed: usize,
    /// Finished files evicted oldest-first to stay within `max_mb`.
    pub evicted_removed: usize,
    /// Empty direct subdirectories removed under `attachments/`.
    pub dirs_removed: usize,
}

/// Metadata collected for a regular cache file without following symlinks.
struct CachedFile {
    /// Path to the regular file inside the cache.
    path: PathBuf,
    /// File length in bytes.
    size: u64,
    /// Last modification timestamp used for age and LRU ordering.
    mtime: SystemTime,
}

/// Removes stale `.part` files, expired files, oldest files above the size cap, and empty
/// subdirectories under `<cache_dir>/attachments/`, `<cache_dir>/previews/`, and
/// `<cache_dir>/clipboard/`.
///
/// Symlinks and files outside those folders are never touched, and I/O errors are ignored
/// without logging file names.
pub fn prune(cache_dir: &Path, config: &CacheConfig, now: SystemTime) -> PruneReport {
    let mut report = PruneReport::default();
    let mut files = Vec::new();
    let mut attachment_subdirs = Vec::new();

    collect_attachments(
        &cache_dir.join("attachments"),
        &mut files,
        &mut attachment_subdirs,
    );
    collect_dir_files(&cache_dir.join("previews"), &mut files);
    collect_dir_files(&cache_dir.join("clipboard"), &mut files);

    // Step 1: sweep stale `.part` files; fresh `.part` files stay untouched and out of steps 2-3.
    let mut finished = Vec::with_capacity(files.len());
    for file in files {
        if is_part_file(&file.path) {
            if now
                .duration_since(file.mtime)
                .is_ok_and(|age| age > PART_MAX_AGE)
                && fs::remove_file(&file.path).is_ok()
            {
                report.part_removed += 1;
            }
        } else {
            finished.push(file);
        }
    }

    // Step 2: remove finished files older than `max_age_days`.
    let max_age = Duration::from_secs(config.max_age_days.saturating_mul(SECS_PER_DAY));
    let mut remaining = Vec::with_capacity(finished.len());
    for file in finished {
        if now
            .duration_since(file.mtime)
            .is_ok_and(|age| age > max_age)
        {
            if fs::remove_file(&file.path).is_ok() {
                report.expired_removed += 1;
            }
        } else {
            remaining.push(file);
        }
    }

    // Step 3: evict oldest finished files across both folders until total bytes <= `max_mb`.
    let max_bytes = config.max_mb.saturating_mul(BYTES_PER_MIB);
    let mut total_bytes: u64 = remaining
        .iter()
        .map(|file| file.size)
        .fold(0u64, u64::saturating_add);
    if total_bytes > max_bytes {
        remaining.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));
        for file in remaining {
            if total_bytes <= max_bytes {
                break;
            }
            match fs::remove_file(&file.path) {
                Ok(()) => {
                    report.evicted_removed += 1;
                    total_bytes = total_bytes.saturating_sub(file.size);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    total_bytes = total_bytes.saturating_sub(file.size);
                }
                Err(_) => {}
            }
        }
    }

    // Step 4: remove empty direct subdirectories under `attachments/`, never the roots themselves.
    for dir in attachment_subdirs {
        if is_real_dir(&dir) && fs::remove_dir(&dir).is_ok() {
            report.dirs_removed += 1;
        }
    }

    report
}

/// Sets `path`'s modified time to `time`.
///
/// # Errors
/// Fails when `path` cannot be opened for writing or its modified timestamp cannot be updated.
pub fn set_modified(path: &Path, time: SystemTime) -> io::Result<()> {
    // Open with write permission (without creating or truncating): Windows `SetFileTime` rejects
    // read-only handles from `File::open` with `ERROR_ACCESS_DENIED`.
    OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(time)
}

/// Updates `path`'s modified time to `SystemTime::now()`, ignoring any error.
pub fn touch(path: &Path) {
    let _ = set_modified(path, SystemTime::now());
}

/// Returns `true` only when `path` itself is a real directory (not a symlink).
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

/// Walks `<cache_dir>/attachments/` up to depth 2, recording real subdirectories and regular files.
fn collect_attachments(
    attachments_dir: &Path,
    files: &mut Vec<CachedFile>,
    subdirs: &mut Vec<PathBuf>,
) {
    if !is_real_dir(attachments_dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(attachments_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            collect_dir_files(&path, files);
            subdirs.push(path);
        } else if ft.is_file() {
            push_if_regular_file(path, files);
        }
    }
}

/// Collects regular files directly inside `dir` (depth 1), skipping symlinks and subdirectories.
fn collect_dir_files(dir: &Path, files: &mut Vec<CachedFile>) {
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_file()) {
            push_if_regular_file(entry.path(), files);
        }
    }
}

/// Records `path` when `symlink_metadata` confirms it is a regular file with a readable `mtime`.
fn push_if_regular_file(path: PathBuf, files: &mut Vec<CachedFile>) {
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_file()
        && let Ok(mtime) = meta.modified()
    {
        files.push(CachedFile {
            path,
            size: meta.len(),
            mtime,
        });
    }
}

/// Returns `true` when the file name is a hidden `.part` temp file (`unique_part_path`).
/// Real cached files strip leading dots, so a user attachment ending in `.part` never matches.
fn is_part_file(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let bytes = name.as_encoded_bytes();
        bytes.starts_with(b".") && bytes.ends_with(b".part")
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use super::*;

    const DAY: Duration = Duration::from_hours(24);

    fn write_sized_file(path: &Path, size: usize, mtime: SystemTime) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![b'x'; size]).unwrap();
        set_modified(path, mtime).unwrap();
    }

    #[test]
    fn prune_removes_stale_part_and_expired_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let now = SystemTime::now();

        let stale_part = cache.join("attachments/MSG-1-0/.photo.jpg.1.0.part");
        let fresh_part = cache.join("previews/.MSG-2-0.jpg.1.1.part");
        let real_part_ext = cache.join("attachments/MSG-7-0/archive.part");
        let old_att = cache.join("attachments/MSG-3-0/old.jpg");
        let old_prev = cache.join("previews/MSG-4-0.jpg");
        let recent_att = cache.join("attachments/MSG-5-0/recent.jpg");
        let future_prev = cache.join("previews/MSG-6-0.jpg");

        write_sized_file(&stale_part, 128, now - 2 * DAY);
        write_sized_file(&fresh_part, 128, now - Duration::from_secs(3600));
        write_sized_file(&real_part_ext, 128, now - 2 * DAY);
        write_sized_file(&old_att, 128, now - 31 * DAY);
        write_sized_file(&old_prev, 128, now - 31 * DAY);
        write_sized_file(&recent_att, 128, now - 29 * DAY);
        write_sized_file(&future_prev, 128, now + DAY);

        let report = prune(cache, &CacheConfig::default(), now);
        assert_eq!(
            report,
            PruneReport {
                part_removed: 1,
                expired_removed: 2,
                evicted_removed: 0,
                dirs_removed: 2,
            }
        );
        assert!(!stale_part.exists());
        assert!(fresh_part.exists());
        assert!(real_part_ext.exists());
        assert!(!old_att.exists());
        assert!(!old_prev.exists());
        assert!(recent_att.exists());
        assert!(future_prev.exists());
        assert!(!cache.join("attachments/MSG-1-0").exists());
        assert!(!cache.join("attachments/MSG-3-0").exists());
        assert!(cache.join("attachments/MSG-5-0").is_dir());
        assert!(cache.join("attachments/MSG-7-0").is_dir());
    }

    #[test]
    fn prune_evicts_oldest_across_both_folders_until_under_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let now = SystemTime::now();
        let size = 500 * 1024;

        let oldest = cache.join("attachments/MSG-1-0/oldest.jpg");
        let middle = cache.join("previews/MSG-2-0.jpg");
        let newest = cache.join("attachments/MSG-3-0/newest.jpg");

        write_sized_file(&oldest, size, now - Duration::from_secs(300));
        write_sized_file(&middle, size, now - Duration::from_secs(200));
        write_sized_file(&newest, size, now - Duration::from_secs(100));

        let config = CacheConfig {
            max_age_days: 30,
            max_mb: 1,
        };
        let report = prune(cache, &config, now);
        assert_eq!(
            report,
            PruneReport {
                part_removed: 0,
                expired_removed: 0,
                evicted_removed: 1,
                dirs_removed: 1,
            }
        );
        assert!(!oldest.exists());
        assert!(middle.exists());
        assert!(newest.exists());
        assert!(!cache.join("attachments/MSG-1-0").exists());
        assert!(cache.join("attachments").is_dir());
        assert!(cache.join("previews").is_dir());
    }

    #[test]
    fn prune_ignores_symlinks_outside_files_and_fresh_parts() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let outside = dir.path().join("outside");
        fs::create_dir_all(cache.join("attachments")).unwrap();
        fs::create_dir_all(cache.join("previews")).unwrap();
        fs::create_dir_all(outside.join("dir")).unwrap();

        let now = SystemTime::now();
        let outside_file = outside.join("secret.txt");
        let outside_dir_file = outside.join("dir/nested.txt");
        let unrelated = cache.join("unrelated.txt");
        let fresh_large_part = cache.join("attachments/MSG-1-0/.big.jpg.1.0.part");

        write_sized_file(&outside_file, 1024, now - 100 * DAY);
        write_sized_file(&outside_dir_file, 1024, now - 100 * DAY);
        write_sized_file(&unrelated, 1024, now - 100 * DAY);
        write_sized_file(
            &fresh_large_part,
            2 * 1024 * 1024,
            now - Duration::from_secs(300),
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside_file, cache.join("previews/link.jpg")).unwrap();
            symlink(outside.join("dir"), cache.join("attachments/MSG-LINK-0")).unwrap();
        }

        let config = CacheConfig {
            max_age_days: 0,
            max_mb: 0,
        };
        let report = prune(&cache, &config, now);
        assert_eq!(report, PruneReport::default());
        assert!(outside_file.exists());
        assert!(outside_dir_file.exists());
        assert!(unrelated.exists());
        assert!(fresh_large_part.exists());
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(cache.join("previews/link.jpg")).is_ok());
            assert!(fs::symlink_metadata(cache.join("attachments/MSG-LINK-0")).is_ok());
        }
    }

    #[test]
    fn touch_refreshes_mtime_so_file_survives_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let base = SystemTime::now();
        let size = 600 * 1024;

        let older = cache.join("previews/older.jpg");
        let newer = cache.join("attachments/MSG-2-0/newer.jpg");

        write_sized_file(&older, size, base - Duration::from_secs(200));
        write_sized_file(&newer, size, base - Duration::from_secs(100));

        touch(&older);
        touch(&cache.join("does-not-exist.jpg"));
        assert!(set_modified(&cache.join("does-not-exist.jpg"), base).is_err());

        let now = SystemTime::now();
        let config = CacheConfig {
            max_age_days: 30,
            max_mb: 1,
        };
        let report = prune(cache, &config, now);
        assert_eq!(
            report,
            PruneReport {
                part_removed: 0,
                expired_removed: 0,
                evicted_removed: 1,
                dirs_removed: 1,
            }
        );
        assert!(older.exists());
        assert!(!newer.exists());
    }

    #[test]
    fn prune_missing_cache_dir_returns_zero() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let report = prune(&missing, &CacheConfig::default(), SystemTime::now());
        assert_eq!(report, PruneReport::default());
    }

    #[test]
    fn prune_tie_breaks_by_path_and_skips_symlinked_roots() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let now = SystemTime::now();
        let same_mtime = now - Duration::from_secs(60);
        let size = 600 * 1024;

        let first = cache.join("attachments/A-0/a.jpg");
        let second = cache.join("attachments/B-0/b.jpg");
        write_sized_file(&first, size, same_mtime);
        write_sized_file(&second, size, same_mtime);

        let config = CacheConfig {
            max_age_days: 30,
            max_mb: 1,
        };
        let report = prune(&cache, &config, now);
        assert_eq!(report.evicted_removed, 1);
        assert!(!first.exists());
        assert!(second.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = dir.path().join("outside");
            write_sized_file(&outside.join("keep.jpg"), 1024, now - 100 * DAY);
            let sym_cache = dir.path().join("sym-cache");
            fs::create_dir_all(&sym_cache).unwrap();
            symlink(&outside, sym_cache.join("previews")).unwrap();
            symlink(&outside, sym_cache.join("attachments")).unwrap();
            let sym_report = prune(
                &sym_cache,
                &CacheConfig {
                    max_age_days: 0,
                    max_mb: 0,
                },
                now,
            );
            assert_eq!(sym_report, PruneReport::default());
            assert!(outside.join("keep.jpg").exists());
        }
    }

    #[test]
    fn prune_sweeps_expired_and_evicts_oldest_files_in_clipboard_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let now = SystemTime::now();

        let stale_part = cache.join("clipboard/.clipboard-1-0.png.1.0.part");
        let expired = cache.join("clipboard/clipboard-old.png");
        let older = cache.join("clipboard/clipboard-older.png");
        let newer = cache.join("clipboard/clipboard-newer.png");
        let size = 600 * 1024;

        write_sized_file(&stale_part, 128, now - 2 * DAY);
        write_sized_file(&expired, 128, now - 31 * DAY);
        write_sized_file(&older, size, now - Duration::from_secs(200));
        write_sized_file(&newer, size, now - Duration::from_secs(100));

        let config = CacheConfig {
            max_age_days: 30,
            max_mb: 1,
        };
        let report = prune(cache, &config, now);
        assert_eq!(
            report,
            PruneReport {
                part_removed: 1,
                expired_removed: 1,
                evicted_removed: 1,
                dirs_removed: 0,
            }
        );
        assert!(!stale_part.exists());
        assert!(!expired.exists());
        assert!(!older.exists());
        assert!(newer.exists());
        assert!(cache.join("clipboard").is_dir());
    }
}
