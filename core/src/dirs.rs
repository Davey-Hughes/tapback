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

fn resolve_app_dir(home: Option<&Path>, xdg: Option<&Path>, fallback: &str) -> io::Result<PathBuf> {
    if let Some(dir) = xdg.filter(|d| d.is_absolute()) {
        return Ok(dir.join(APP));
    }
    let home = home.filter(|h| h.is_absolute()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "HOME is not set to an absolute path",
        )
    })?;
    Ok(base_dir(home, None, fallback).join(APP))
}

fn app_dir(var: &str, fallback: &str) -> io::Result<PathBuf> {
    let xdg = std::env::var_os(var).map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_app_dir(home.as_deref(), xdg.as_deref(), fallback)
}

/// `<XDG_CONFIG_HOME or ~/.config>/tapback`.
///
/// # Errors
/// Fails when `XDG_CONFIG_HOME` is unset or not absolute and `HOME` is unset or not absolute.
pub fn config_dir() -> io::Result<PathBuf> {
    app_dir("XDG_CONFIG_HOME", ".config")
}

/// `<XDG_STATE_HOME or ~/.local/state>/tapback`.
///
/// # Errors
/// Fails when `XDG_STATE_HOME` is unset or not absolute and `HOME` is unset or not absolute.
pub fn state_dir() -> io::Result<PathBuf> {
    app_dir("XDG_STATE_HOME", ".local/state")
}

/// `<XDG_CACHE_HOME or ~/.cache>/tapback`.
///
/// # Errors
/// Fails when `XDG_CACHE_HOME` is unset or not absolute and `HOME` is unset or not absolute.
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

    #[test]
    fn resolve_app_dir_uses_absolute_xdg_without_valid_home() {
        for home in [None, Some(Path::new("")), Some(Path::new("rel/home"))] {
            assert_eq!(
                resolve_app_dir(home, Some(Path::new("/x/state")), ".local/state").unwrap(),
                Path::new("/x/state/tapback")
            );
        }
        for bad_xdg in [None, Some(Path::new("")), Some(Path::new("rel/state"))] {
            assert_eq!(
                resolve_app_dir(Some(Path::new("/home/u")), bad_xdg, ".local/state").unwrap(),
                Path::new("/home/u/.local/state/tapback")
            );
            let err = resolve_app_dir(None, bad_xdg, ".local/state").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            let err = resolve_app_dir(Some(Path::new("rel")), bad_xdg, ".local/state").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
        }
    }
}
