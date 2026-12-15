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

#[cfg(any(not(windows), test))]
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

#[cfg(not(windows))]
fn app_dir(var: &str, fallback: &str) -> io::Result<PathBuf> {
    let xdg = std::env::var_os(var).map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_app_dir(home.as_deref(), xdg.as_deref(), fallback)
}

#[cfg(any(windows, test))]
fn join_segments(root: &Path, segments: &[&str]) -> PathBuf {
    segments
        .iter()
        .fold(root.to_path_buf(), |path, seg| path.join(seg))
}

#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn resolve_windows_dir(
    xdg: Option<&Path>,
    preferred: Option<&Path>,
    userprofile: Option<&Path>,
    profile_fallback: &[&str],
    home: Option<&Path>,
    xdg_fallback: &[&str],
    subdir: Option<&str>,
    missing_msg: &str,
) -> io::Result<PathBuf> {
    // Honor explicit absolute XDG_*_HOME first so CI/dev overrides stay uniform, while ignoring
    // relative values that would otherwise resolve against the working directory.
    if let Some(dir) = xdg.filter(|d| d.is_absolute()) {
        return Ok(dir.join(APP));
    }
    let append_app = |base: PathBuf| {
        let app_dir = base.join(APP);
        match subdir {
            Some(sub) => app_dir.join(sub),
            None => app_dir,
        }
    };
    if let Some(dir) = preferred.filter(|d| d.is_absolute()) {
        return Ok(append_app(dir.to_path_buf()));
    }
    if let Some(profile) = userprofile.filter(|d| d.is_absolute()) {
        return Ok(append_app(join_segments(profile, profile_fallback)));
    }
    if let Some(home) = home.filter(|d| d.is_absolute()) {
        return Ok(join_segments(home, xdg_fallback).join(APP));
    }
    Err(io::Error::new(io::ErrorKind::NotFound, missing_msg))
}

#[cfg(windows)]
fn windows_app_dir(
    xdg_var: &str,
    preferred_var: &str,
    profile_fallback: &[&str],
    xdg_fallback: &[&str],
    subdir: Option<&str>,
    missing_msg: &str,
) -> io::Result<PathBuf> {
    let xdg = std::env::var_os(xdg_var).map(PathBuf::from);
    let preferred = std::env::var_os(preferred_var).map(PathBuf::from);
    let userprofile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_windows_dir(
        xdg.as_deref(),
        preferred.as_deref(),
        userprofile.as_deref(),
        profile_fallback,
        home.as_deref(),
        xdg_fallback,
        subdir,
        missing_msg,
    )
}

fn resolve_home_dir(
    is_windows: bool,
    home: Option<&Path>,
    userprofile: Option<&Path>,
) -> Option<PathBuf> {
    if is_windows && let Some(profile) = userprofile.filter(|p| p.is_absolute()) {
        return Some(profile.to_path_buf());
    }
    home.filter(|p| p.is_absolute()).map(Path::to_path_buf)
}

/// Returns the user's home directory when set to an absolute path.
///
/// On Windows this prefers `USERPROFILE` and falls back to `HOME` (for MSYS/Git Bash shells);
/// on Unix it reads `HOME`. Relative or empty values are ignored.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let userprofile = cfg!(windows)
        .then(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .flatten();
    resolve_home_dir(cfg!(windows), home.as_deref(), userprofile.as_deref())
}

/// `<XDG_CONFIG_HOME or ~/.config>/tapback` on Unix, or
/// `<XDG_CONFIG_HOME or %APPDATA%>/tapback` on Windows.
///
/// # Errors
/// Fails when none of the candidate directories is set to an absolute path.
pub fn config_dir() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        windows_app_dir(
            "XDG_CONFIG_HOME",
            "APPDATA",
            &["AppData", "Roaming"],
            &[".config"],
            None,
            "APPDATA, USERPROFILE, and HOME are not set to absolute paths",
        )
    }
    #[cfg(not(windows))]
    {
        app_dir("XDG_CONFIG_HOME", ".config")
    }
}

/// `<XDG_STATE_HOME or ~/.local/state>/tapback` on Unix, or
/// `<XDG_STATE_HOME>/tapback` / `%LOCALAPPDATA%/tapback/state` on Windows.
///
/// # Errors
/// Fails when none of the candidate directories is set to an absolute path.
pub fn state_dir() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        windows_app_dir(
            "XDG_STATE_HOME",
            "LOCALAPPDATA",
            &["AppData", "Local"],
            &[".local", "state"],
            Some("state"),
            "LOCALAPPDATA, USERPROFILE, and HOME are not set to absolute paths",
        )
    }
    #[cfg(not(windows))]
    {
        app_dir("XDG_STATE_HOME", ".local/state")
    }
}

/// `<XDG_CACHE_HOME or ~/.cache>/tapback` on Unix, or
/// `<XDG_CACHE_HOME>/tapback` / `%LOCALAPPDATA%/tapback/cache` on Windows.
///
/// # Errors
/// Fails when none of the candidate directories is set to an absolute path.
pub fn cache_dir() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        windows_app_dir(
            "XDG_CACHE_HOME",
            "LOCALAPPDATA",
            &["AppData", "Local"],
            &[".cache"],
            Some("cache"),
            "LOCALAPPDATA, USERPROFILE, and HOME are not set to absolute paths",
        )
    }
    #[cfg(not(windows))]
    {
        app_dir("XDG_CACHE_HOME", ".cache")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(rel: &str) -> PathBuf {
        #[cfg(windows)]
        {
            PathBuf::from(format!(r"C:\{}", rel.replace('/', r"\")))
        }
        #[cfg(not(windows))]
        {
            PathBuf::from(format!("/{rel}"))
        }
    }

    #[test]
    fn base_dir_prefers_absolute_xdg() {
        let home = abs("home/u");
        let xdg_state = abs("x/state");
        assert_eq!(base_dir(&home, Some(&xdg_state), ".local/state"), xdg_state);
        for bad in ["", "rel/state"] {
            assert_eq!(
                base_dir(&home, Some(Path::new(bad)), ".local/state"),
                home.join(".local/state")
            );
        }
        assert_eq!(base_dir(&home, None, ".cache"), home.join(".cache"));
    }

    #[test]
    fn resolve_app_dir_uses_absolute_xdg_without_valid_home() {
        let home_u = abs("home/u");
        let xdg_state = abs("x/state");
        for home in [None, Some(Path::new("")), Some(Path::new("rel/home"))] {
            assert_eq!(
                resolve_app_dir(home, Some(&xdg_state), ".local/state").unwrap(),
                xdg_state.join("tapback")
            );
        }
        for bad_xdg in [None, Some(Path::new("")), Some(Path::new("rel/state"))] {
            assert_eq!(
                resolve_app_dir(Some(&home_u), bad_xdg, ".local/state").unwrap(),
                home_u.join(".local/state").join("tapback")
            );
            let err = resolve_app_dir(None, bad_xdg, ".local/state").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            let err = resolve_app_dir(Some(Path::new("rel")), bad_xdg, ".local/state").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
        }
    }

    #[test]
    fn resolve_windows_dir_prefers_xdg_then_appdata_then_userprofile_then_home() {
        let xdg = abs("xdg/cfg");
        let appdata = abs("Users/u/AppData/Roaming");
        let userprofile = abs("Users/u");
        let home = abs("home/u");
        let missing = "APPDATA, USERPROFILE, and HOME are not set to absolute paths";
        let resolve_cfg = |xdg_dir, preferred, profile, home_dir| {
            resolve_windows_dir(
                xdg_dir,
                preferred,
                profile,
                &["AppData", "Roaming"],
                home_dir,
                &[".config"],
                None,
                missing,
            )
        };

        assert_eq!(
            resolve_cfg(Some(&xdg), Some(&appdata), Some(&userprofile), Some(&home)).unwrap(),
            xdg.join("tapback")
        );
        for bad_xdg in [
            Some(Path::new("")),
            Some(Path::new(r"rel\cfg")),
            Some(Path::new("rel/cfg")),
        ] {
            assert_eq!(
                resolve_cfg(bad_xdg, Some(&appdata), Some(&userprofile), Some(&home)).unwrap(),
                appdata.join("tapback")
            );
        }
        for bad_appdata in [None, Some(Path::new("")), Some(Path::new(r"rel\appdata"))] {
            assert_eq!(
                resolve_cfg(None, bad_appdata, Some(&userprofile), Some(&home)).unwrap(),
                userprofile.join("AppData").join("Roaming").join("tapback")
            );
        }
        for bad_profile in [None, Some(Path::new("")), Some(Path::new(r"rel\profile"))] {
            assert_eq!(
                resolve_cfg(None, None, bad_profile, Some(&home)).unwrap(),
                home.join(".config").join("tapback")
            );
        }
    }

    #[test]
    fn resolve_windows_dir_handles_localappdata_state_and_cache() {
        let xdg = abs("xdg/state");
        let localappdata = abs("Users/u/AppData/Local");
        let userprofile = abs("Users/u");
        let home = abs("home/u");
        let local_missing = "LOCALAPPDATA, USERPROFILE, and HOME are not set to absolute paths";

        assert_eq!(
            resolve_windows_dir(
                None,
                Some(&localappdata),
                Some(&userprofile),
                &["AppData", "Local"],
                Some(&home),
                &[".local", "state"],
                Some("state"),
                local_missing,
            )
            .unwrap(),
            localappdata.join("tapback").join("state")
        );
        assert_eq!(
            resolve_windows_dir(
                None,
                Some(&localappdata),
                Some(&userprofile),
                &["AppData", "Local"],
                Some(&home),
                &[".cache"],
                Some("cache"),
                local_missing,
            )
            .unwrap(),
            localappdata.join("tapback").join("cache")
        );
        assert_eq!(
            resolve_windows_dir(
                None,
                None,
                Some(&userprofile),
                &["AppData", "Local"],
                Some(&home),
                &[".local", "state"],
                Some("state"),
                local_missing,
            )
            .unwrap(),
            userprofile
                .join("AppData")
                .join("Local")
                .join("tapback")
                .join("state")
        );
        assert_eq!(
            resolve_windows_dir(
                Some(&xdg),
                Some(&localappdata),
                Some(&userprofile),
                &["AppData", "Local"],
                Some(&home),
                &[".cache"],
                Some("cache"),
                local_missing,
            )
            .unwrap(),
            xdg.join("tapback")
        );
        assert_eq!(
            resolve_windows_dir(
                None,
                None,
                None,
                &["AppData", "Local"],
                Some(&home),
                &[".local", "state"],
                Some("state"),
                local_missing,
            )
            .unwrap(),
            home.join(".local").join("state").join("tapback")
        );
    }

    #[test]
    fn resolve_windows_dir_errors_when_no_candidate_is_absolute() {
        let config_missing = "APPDATA, USERPROFILE, and HOME are not set to absolute paths";
        let local_missing = "LOCALAPPDATA, USERPROFILE, and HOME are not set to absolute paths";

        let err = resolve_windows_dir(
            Some(Path::new(r"rel\xdg")),
            Some(Path::new(r"rel\appdata")),
            Some(Path::new(r"rel\profile")),
            &["AppData", "Roaming"],
            Some(Path::new("rel/home")),
            &[".config"],
            None,
            config_missing,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("APPDATA"));
        assert!(err.to_string().contains("USERPROFILE"));

        let err = resolve_windows_dir(
            None,
            None,
            None,
            &["AppData", "Local"],
            None,
            &[".cache"],
            Some("cache"),
            local_missing,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("LOCALAPPDATA"));
        assert!(err.to_string().contains("USERPROFILE"));
    }

    #[test]
    fn resolve_home_dir_prefers_userprofile_on_windows_and_ignores_relative() {
        let home = abs("home/u");
        let userprofile = abs("Users/u");

        // Unix reads HOME only and ignores USERPROFILE and relative/empty HOME.
        assert_eq!(
            resolve_home_dir(false, Some(&home), Some(&userprofile)),
            Some(home.clone())
        );
        for bad in [None, Some(Path::new("")), Some(Path::new("rel/home"))] {
            assert_eq!(resolve_home_dir(false, bad, Some(&userprofile)), None);
        }

        // Windows prefers USERPROFILE over HOME and falls back to absolute HOME.
        assert_eq!(
            resolve_home_dir(true, Some(&home), Some(&userprofile)),
            Some(userprofile)
        );
        for bad_profile in [None, Some(Path::new("")), Some(Path::new(r"rel\profile"))] {
            assert_eq!(
                resolve_home_dir(true, Some(&home), bad_profile),
                Some(home.clone())
            );
            for bad_home in [None, Some(Path::new("")), Some(Path::new("rel/home"))] {
                assert_eq!(resolve_home_dir(true, bad_home, bad_profile), None);
            }
        }
    }
}
