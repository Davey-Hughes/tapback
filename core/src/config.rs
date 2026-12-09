//! The config file and the choice between running imsg here or over ssh.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

const DEFAULT_IMSG_PATH: &str = "/opt/homebrew/bin/imsg";

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub ssh: Option<SshConfig>,
    pub ui: UiConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshConfig {
    pub host: String,
    /// Homebrew is not on `PATH` for non-interactive ssh commands, so the default is absolute.
    #[serde(default = "default_imsg_path")]
    pub imsg_path: String,
}

fn default_imsg_path() -> String {
    DEFAULT_IMSG_PATH.to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiConfig {
    pub mouse: bool,
    /// What opens an attachment: a program and its arguments, split on whitespace and run without
    /// a shell, with the file's path added last. `None` uses the platform's own opener.
    pub open_command: Option<String>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mouse: true,
            open_command: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read the config file {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("the config file {} is not valid: {source}", path.display())]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error(
        "no ssh host is set, and imsg only runs on a Mac. Set [ssh].host in {} or pass --host <host>",
        config_path.display()
    )]
    NoHost { config_path: PathBuf },
    #[error("the ssh host is not usable: {0}")]
    BadHost(String),
    #[error(
        "imsg was not found on PATH or at {DEFAULT_IMSG_PATH}. Install it, or set [ssh].host to run it on another machine"
    )]
    ImsgNotFound,
}

/// A missing file is the default config; any other read failure is an error.
///
/// # Errors
/// `Read` when the file exists but cannot be read; `Parse` when it is not valid TOML or holds a
/// key tapback does not know.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_owned(),
                source,
            });
        }
    };
    toml::from_str(&text).map_err(|source| ConfigError::Parse {
        path: path.to_owned(),
        source,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Other,
}

impl Platform {
    #[must_use]
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Other
        }
    }
}

#[must_use]
pub fn default_open_command(platform: Platform) -> &'static str {
    match platform {
        Platform::MacOs => "open",
        Platform::Other => "xdg-open",
    }
}

/// Command-line flags that win over the file.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub host: Option<String>,
    pub local: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Local { imsg: PathBuf },
    Ssh { host: String, imsg_path: String },
}

/// Decides where imsg runs. `find` looks a program up on `PATH`; `config_path` is only named in
/// the error that tells the user where to set a host.
///
/// # Errors
/// `NoHost` on a non-Mac with nothing to connect to; `BadHost` for a host ssh could take for an
/// option or split into several arguments; `ImsgNotFound` when local mode finds no imsg.
pub fn resolve_mode(
    config: &Config,
    config_path: &Path,
    overrides: &Overrides,
    platform: Platform,
    find: &dyn Fn(&str) -> Option<PathBuf>,
) -> Result<Mode, ConfigError> {
    // `--local` wins over everything so one flag always gets the user back to this machine.
    if !overrides.local {
        let host = overrides
            .host
            .as_deref()
            .or(config.ssh.as_ref().map(|s| s.host.as_str()));
        if let Some(host) = host {
            check_host(host)?;
            let imsg_path = config
                .ssh
                .as_ref()
                .map_or_else(default_imsg_path, |s| s.imsg_path.clone());
            return Ok(Mode::Ssh {
                host: host.to_owned(),
                imsg_path,
            });
        }
        if platform == Platform::Other {
            return Err(ConfigError::NoHost {
                config_path: config_path.to_owned(),
            });
        }
    }
    let fallback = PathBuf::from(DEFAULT_IMSG_PATH);
    find("imsg")
        .or_else(|| fallback.exists().then_some(fallback))
        .map(|imsg| Mode::Local { imsg })
        .ok_or(ConfigError::ImsgNotFound)
}

/// The host becomes an ssh argument: a leading `-` would be read as an option (`-oProxyCommand=…`
/// runs a command), and whitespace or control characters never belong in a host name.
fn check_host(host: &str) -> Result<(), ConfigError> {
    let bad = |why: &str| Err(ConfigError::BadHost(why.to_owned()));
    if host.is_empty() {
        return bad("it is empty");
    }
    if host.starts_with('-') {
        return bad("it starts with `-`, which ssh would read as an option");
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return bad("it contains whitespace or a control character");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
# Leave out [ssh] to run imsg on this machine.
[ssh]
host = "mac"                         # anything ssh accepts: an alias, user@host

[ui]
mouse = true
open_command = "xdg-open"
"#;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        load(&path)
    }

    fn no_imsg(_: &str) -> Option<PathBuf> {
        None
    }

    fn path() -> &'static Path {
        Path::new("/c/tapback/config.toml")
    }

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = load(&dir.path().join("none.toml")).unwrap();
        assert!(config.ssh.is_none());
        assert!(config.ui.mouse);
    }

    #[test]
    fn parses_full_config() {
        let config = parse(FULL).unwrap();
        let ssh = config.ssh.unwrap();
        assert_eq!(ssh.host, "mac");
        assert_eq!(ssh.imsg_path, "/opt/homebrew/bin/imsg");
        assert_eq!(config.ui.open_command.as_deref(), Some("xdg-open"));
    }

    #[test]
    fn unknown_key_is_an_error() {
        let err = parse("[ui]\nmosue = true\n").unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
    }

    #[test]
    fn flags_override_config() {
        let config = parse(FULL).unwrap();
        let host = Overrides {
            host: Some("other".into()),
            local: false,
        };
        let mode = resolve_mode(&config, path(), &host, Platform::Other, &no_imsg).unwrap();
        assert_eq!(
            mode,
            Mode::Ssh {
                host: "other".into(),
                imsg_path: "/opt/homebrew/bin/imsg".into()
            }
        );
        let local = Overrides {
            host: None,
            local: true,
        };
        let find = |_: &str| Some(PathBuf::from("/usr/bin/imsg"));
        let mode = resolve_mode(&config, path(), &local, Platform::Other, &find).unwrap();
        assert_eq!(
            mode,
            Mode::Local {
                imsg: "/usr/bin/imsg".into()
            }
        );
    }

    #[test]
    fn linux_without_host_says_where_to_set_it() {
        let err = resolve_mode(
            &Config::default(),
            path(),
            &Overrides::default(),
            Platform::Other,
            &no_imsg,
        )
        .unwrap_err();
        assert!(matches!(&err, ConfigError::NoHost { config_path } if config_path == path()));
        let text = err.to_string();
        assert!(text.contains("[ssh].host") && text.contains("/c/tapback/config.toml"));
    }

    #[test]
    fn macos_without_config_runs_locally() {
        let find = |name: &str| {
            assert_eq!(name, "imsg");
            Some(PathBuf::from("/usr/local/bin/imsg"))
        };
        let mode = resolve_mode(
            &Config::default(),
            path(),
            &Overrides::default(),
            Platform::MacOs,
            &find,
        )
        .unwrap();
        assert_eq!(
            mode,
            Mode::Local {
                imsg: "/usr/local/bin/imsg".into()
            }
        );
    }

    #[test]
    fn rejects_host_that_looks_like_an_option() {
        for bad in ["-oProxyCommand=x", "", "a b"] {
            let o = Overrides {
                host: Some(bad.into()),
                local: false,
            };
            let err = resolve_mode(&Config::default(), path(), &o, Platform::Other, &no_imsg)
                .unwrap_err();
            assert!(matches!(err, ConfigError::BadHost(_)), "{bad:?}");
        }
    }

    #[test]
    fn rejects_bad_host_from_the_config() {
        for bad in ["-oProxyCommand=x", "", "a b"] {
            let config = parse(&format!("[ssh]\nhost = {bad:?}\n")).unwrap();
            let err = resolve_mode(
                &config,
                path(),
                &Overrides::default(),
                Platform::Other,
                &no_imsg,
            )
            .unwrap_err();
            assert!(matches!(err, ConfigError::BadHost(_)), "{bad:?}");
        }
    }

    #[test]
    fn local_beats_host_when_both_are_given() {
        let config = parse(FULL).unwrap();
        let both = Overrides {
            host: Some("other".into()),
            local: true,
        };
        let find = |_: &str| Some(PathBuf::from("/usr/bin/imsg"));
        let mode = resolve_mode(&config, path(), &both, Platform::Other, &find).unwrap();
        assert_eq!(
            mode,
            Mode::Local {
                imsg: "/usr/bin/imsg".into()
            }
        );
    }

    #[test]
    fn defaults() {
        assert_eq!(default_open_command(Platform::MacOs), "open");
        assert_eq!(default_open_command(Platform::Other), "xdg-open");
    }
}
