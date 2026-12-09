//! Where tapback keeps its config, state and cache.

use std::io;
use std::path::{Path, PathBuf};

const APP: &str = "tapback";

/// An absolute `xdg` wins on every platform; an empty or relative one is ignored, as the XDG
/// spec says, so a stray `XDG_STATE_HOME=state` cannot scatter files under the working directory.
#[must_use]
pub fn base_dir(home: &Path, xdg: Option<&Path>, fallback: &str) -> PathBuf {
    match xdg {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        _ => home.join(fallback),
    }
}

fn app_dir(var: &str, fallback: &str) -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "HOME is not set to an absolute path",
            )
        })?;
    let xdg = std::env::var_os(var).map(PathBuf::from);
    Ok(base_dir(&home, xdg.as_deref(), fallback).join(APP))
}

/// `<XDG_CONFIG_HOME or ~/.config>/tapback`.
///
/// # Errors
/// Fails when `HOME` is unset or not absolute.
pub fn config_dir() -> io::Result<PathBuf> {
    app_dir("XDG_CONFIG_HOME", ".config")
}

/// `<XDG_STATE_HOME or ~/.local/state>/tapback`.
///
/// # Errors
/// Fails when `HOME` is unset or not absolute.
pub fn state_dir() -> io::Result<PathBuf> {
    app_dir("XDG_STATE_HOME", ".local/state")
}

/// `<XDG_CACHE_HOME or ~/.cache>/tapback`.
///
/// # Errors
/// Fails when `HOME` is unset or not absolute.
pub fn cache_dir() -> io::Result<PathBuf> {
    app_dir("XDG_CACHE_HOME", ".cache")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_dir_prefers_absolute_xdg() {
        let home = Path::new("/home/u");
        assert_eq!(
            base_dir(home, Some(Path::new("/x/state")), ".local/state"),
            Path::new("/x/state")
        );
        for bad in ["", "rel/state"] {
            assert_eq!(
                base_dir(home, Some(Path::new(bad)), ".local/state"),
                Path::new("/home/u/.local/state")
            );
        }
        assert_eq!(base_dir(home, None, ".cache"), Path::new("/home/u/.cache"));
    }
}
