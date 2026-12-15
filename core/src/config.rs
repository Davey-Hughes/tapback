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
    pub photos: PhotosConfig,
    pub cache: CacheConfig,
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

/// How consecutive messages from the same sender are framed in the conversation pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageStyle {
    /// A vertical accent rail beside each sender group.
    Rail,
    /// A rounded box around each sender group.
    #[default]
    Box,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiConfig {
    pub mouse: bool,
    pub vim: bool,
    /// What opens an attachment: a program and its arguments, split on whitespace and run without
    /// a shell, with the file's path added last. `None` uses the platform's own opener.
    pub open_command: Option<String>,
    /// How consecutive-sender message groups are framed in the conversation pane.
    pub message_style: MessageStyle,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mouse: true,
            vim: false,
            open_command: None,
            message_style: MessageStyle::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PhotosConfig {
    pub inline: bool,
    pub prefetch_max_mb: u64,
}

impl Default for PhotosConfig {
    fn default() -> Self {
        Self {
            inline: true,
            prefetch_max_mb: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CacheConfig {
    pub max_age_days: u64,
    pub max_mb: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_age_days: 30,
            max_mb: 1024,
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
    /// `origin` is where the host was set, `--host` or the config file's `[ssh].host`, so the
    /// message names the one to fix.
    #[error("the ssh host from {origin} is not usable: {why}")]
    BadHost { origin: String, why: &'static str },
    #[error(
        "the imsg path from [ssh].imsg_path in {} is not usable: {why}",
        config_path.display()
    )]
    BadImsgPath {
        config_path: PathBuf,
        why: &'static str,
    },
    /// `local_flag`: `--local` asked for this machine, which sets any host aside, so the advice
    /// is to leave the flag out rather than to set a host.
    #[error(
        "imsg was not found on PATH or at {DEFAULT_IMSG_PATH}. Install it, or {}",
        if *.local_flag {
            "leave out --local to run it over ssh"
        } else {
            "set [ssh].host to run it on another machine"
        }
    )]
    ImsgNotFound { local_flag: bool },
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
    Windows,
    Other,
}

impl Platform {
    #[must_use]
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

/// Returns the fallback opener command for `platform` when `ui.open_command` is unset.
///
/// On Windows, unset `ui.open_command` is handled by `WindowsOpener`; `"powershell.exe"` is the
/// command-string fallback when a bare command name is needed.
#[must_use]
pub fn default_open_command(platform: Platform) -> &'static str {
    match platform {
        Platform::MacOs => "open",
        Platform::Windows => "powershell.exe",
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

/// Decides where imsg runs. `find` looks a program up as a shell would: a bare name on `PATH`,
/// a path where it is. `config_path` is only named in errors, to say where a host is set.
///
/// # Errors
/// `NoHost` on a non-Mac with nothing to connect to; `BadHost` for a host ssh could take for an
/// option or split into several arguments; `BadImsgPath` for an empty or control-character
/// `[ssh].imsg_path`; `ImsgNotFound` when local mode finds no imsg.
pub fn resolve_mode(
    config: &Config,
    config_path: &Path,
    overrides: &Overrides,
    platform: Platform,
    find: &dyn Fn(&str) -> Option<PathBuf>,
) -> Result<Mode, ConfigError> {
    // `--local` wins over everything so one flag always gets the user back to this machine.
    if !overrides.local {
        let host = match (&overrides.host, &config.ssh) {
            (Some(host), _) => Some((host, "--host".to_owned())),
            (None, Some(ssh)) => Some((
                &ssh.host,
                format!("[ssh].host in {}", config_path.display()),
            )),
            (None, None) => None,
        };
        if let Some((host, origin)) = host {
            check_host(host).map_err(|why| ConfigError::BadHost { origin, why })?;
            let imsg_path = config
                .ssh
                .as_ref()
                .map_or_else(default_imsg_path, |s| s.imsg_path.clone());
            check_imsg_path(&imsg_path).map_err(|why| ConfigError::BadImsgPath {
                config_path: config_path.to_owned(),
                why,
            })?;
            return Ok(Mode::Ssh {
                host: host.to_owned(),
                imsg_path,
            });
        }
        if platform != Platform::MacOs {
            return Err(ConfigError::NoHost {
                config_path: config_path.to_owned(),
            });
        }
    }
    find("imsg")
        .or_else(|| find(DEFAULT_IMSG_PATH))
        .map(|imsg| Mode::Local { imsg })
        .ok_or(ConfigError::ImsgNotFound {
            local_flag: overrides.local,
        })
}

/// Validates both plain OpenSSH destinations and `ssh://[user@]host[:port]` URIs before
/// passing them to ssh: a leading `-` would be read as an option (`-oProxyCommand=…` runs a
/// command), whitespace or control characters never belong in a host, and malformed URIs would
/// otherwise fail inconsistently or be rejected only after entering raw mode.
fn check_host(host: &str) -> Result<(), &'static str> {
    if host.is_empty() {
        return Err("it is empty");
    }
    if host.starts_with('-') {
        return Err("it starts with `-`, which ssh would read as an option");
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("it contains whitespace or a control character");
    }
    if let Some((scheme, rest)) = host.split_once("://") {
        return check_ssh_uri(scheme, rest);
    }
    // OpenSSH splits plain destinations at the last `@`, so check the user and host segments too.
    if let Some((user, hostname)) = host.rsplit_once('@') {
        if user.is_empty() {
            return Err("the user before `@` is empty");
        }
        if hostname.is_empty() {
            return Err("the host name is empty");
        }
        if hostname.starts_with('-') {
            return Err("the host name starts with `-`, which ssh would read as an option");
        }
    }
    Ok(())
}

/// Validates `[ssh].imsg_path` before quoting it for the remote shell.
fn check_imsg_path(imsg_path: &str) -> Result<(), &'static str> {
    if imsg_path.trim().is_empty() {
        return Err("it is empty");
    }
    if imsg_path.chars().any(char::is_control) {
        return Err("it contains a control character");
    }
    Ok(())
}

/// Validates an `ssh://[user@]host[:port]` URI so malformed schemes, embedded credentials,
/// paths/queries/fragments, bracketed IPv6 literals, option-like user/host segments, and
/// out-of-range ports are rejected at startup.
fn check_ssh_uri(scheme: &str, rest: &str) -> Result<(), &'static str> {
    if scheme != "ssh" {
        return Err("only lowercase ssh:// URIs are supported");
    }
    if rest.contains(['/', '?', '#']) {
        return Err("ssh:// URIs cannot include a path, query, or fragment");
    }
    let host_port = if let Some((user, host_port)) = rest.split_once('@') {
        if host_port.contains('@') {
            return Err("it contains more than one `@`");
        }
        if user.is_empty() {
            return Err("the user before `@` is empty");
        }
        if user.starts_with('-') {
            return Err("the user starts with `-`, which ssh would reject");
        }
        if user.contains(':') {
            return Err("passwords in ssh:// URIs are not supported");
        }
        host_port
    } else {
        rest
    };
    if host_port.contains(['[', ']']) {
        return Err(
            "bracketed IPv6 addresses are not supported in ssh:// URIs; use ~/.ssh/config instead",
        );
    }
    let hostname = if let Some((hostname, port_str)) = host_port.split_once(':') {
        if port_str.contains(':') {
            return Err("it contains more than one `:`");
        }
        if port_str.is_empty()
            || !port_str.bytes().all(|b| b.is_ascii_digit())
            || port_str.parse::<u16>().ok().is_none_or(|p| p == 0)
        {
            return Err("the port must be a number between 1 and 65535");
        }
        hostname
    } else {
        host_port
    };
    if hostname.is_empty() {
        return Err("the host name is empty");
    }
    if hostname.starts_with('-') {
        return Err("the host name starts with `-`, which ssh would read as an option");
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
        #[cfg(windows)]
        {
            Path::new(r"C:\c\tapback\config.toml")
        }
        #[cfg(not(windows))]
        {
            Path::new("/c/tapback/config.toml")
        }
    }

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = load(&dir.path().join("none.toml")).unwrap();
        assert!(config.ssh.is_none());
        assert!(config.ui.mouse);
        assert_eq!(config.ui.message_style, MessageStyle::Box);
        assert!(!config.ui.vim);
    }

    #[test]
    fn parses_full_config() {
        let config = parse(FULL).unwrap();
        let ssh = config.ssh.unwrap();
        assert_eq!(ssh.host, "mac");
        assert_eq!(ssh.imsg_path, "/opt/homebrew/bin/imsg");
        assert!(!config.ui.vim);
        assert_eq!(config.ui.open_command.as_deref(), Some("xdg-open"));
    }

    #[test]
    fn parses_ui_vim() {
        let config = parse("[ui]\nvim = true\n").unwrap();
        assert!(config.ui.vim);
        assert!(config.ui.mouse);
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
        assert!(text.contains("[ssh].host") && text.contains(&path().display().to_string()));
    }

    #[test]
    fn windows_without_host_requires_ssh_host() {
        let err = resolve_mode(
            &Config::default(),
            path(),
            &Overrides::default(),
            Platform::Windows,
            &no_imsg,
        )
        .unwrap_err();
        assert!(matches!(&err, ConfigError::NoHost { config_path } if config_path == path()));
        assert_eq!(default_open_command(Platform::Windows), "powershell.exe");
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
            assert!(matches!(err, ConfigError::BadHost { .. }), "{bad:?}");
            let text = err.to_string();
            assert!(
                text.contains("--host") && !text.contains("[ssh].host"),
                "{text}"
            );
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
            assert!(matches!(err, ConfigError::BadHost { .. }), "{bad:?}");
            let text = err.to_string();
            assert!(
                text.contains(&format!("[ssh].host in {}", path().display())),
                "{text}"
            );
        }
    }

    #[test]
    fn accepts_valid_ssh_uris_and_plain_destinations() {
        let valid = [
            "mac",
            "user@mac.example.com",
            "::1",
            "2001:db8::1",
            "user@2001:db8::1",
            "ssh://mac",
            "ssh://user@mac.example.com",
            "ssh://mac.example.com:2222",
            "ssh://user@mac.example.com:2222",
            "ssh://mac:1",
            "ssh://mac:65535",
        ];
        for host in valid {
            let overrides = Overrides {
                host: Some(host.into()),
                local: false,
            };
            let mode = resolve_mode(
                &Config::default(),
                path(),
                &overrides,
                Platform::Other,
                &no_imsg,
            )
            .unwrap();
            assert_eq!(
                mode,
                Mode::Ssh {
                    host: host.into(),
                    imsg_path: DEFAULT_IMSG_PATH.into(),
                },
                "flag {host:?}"
            );

            let config = parse(&format!("[ssh]\nhost = {host:?}\n")).unwrap();
            let mode = resolve_mode(
                &config,
                path(),
                &Overrides::default(),
                Platform::Other,
                &no_imsg,
            )
            .unwrap();
            assert_eq!(
                mode,
                Mode::Ssh {
                    host: host.into(),
                    imsg_path: DEFAULT_IMSG_PATH.into(),
                },
                "config {host:?}"
            );
        }
    }

    const INVALID_SSH_URI_CASES: &[(&str, &str)] = &[
        // Unsupported / uppercase scheme
        ("tcp://mac", "only lowercase ssh:// URIs are supported"),
        ("http://mac", "only lowercase ssh:// URIs are supported"),
        ("://mac", "only lowercase ssh:// URIs are supported"),
        (
            "SSH://mac.example.com",
            "only lowercase ssh:// URIs are supported",
        ),
        (
            "Ssh://mac.example.com",
            "only lowercase ssh:// URIs are supported",
        ),
        // Path, query, or fragment
        (
            "ssh://mac/",
            "ssh:// URIs cannot include a path, query, or fragment",
        ),
        (
            "ssh://mac/opt/homebrew/bin/imsg",
            "ssh:// URIs cannot include a path, query, or fragment",
        ),
        (
            "ssh://mac?foo=bar",
            "ssh:// URIs cannot include a path, query, or fragment",
        ),
        (
            "ssh://mac#frag",
            "ssh:// URIs cannot include a path, query, or fragment",
        ),
        // Empty / malformed user or embedded password
        ("ssh://@mac", "the user before `@` is empty"),
        ("ssh://user@", "the host name is empty"),
        ("ssh://a@b@mac", "it contains more than one `@`"),
        (
            "ssh://user:pass@mac",
            "passwords in ssh:// URIs are not supported",
        ),
        (
            "ssh://-user@mac",
            "the user starts with `-`, which ssh would reject",
        ),
        // Empty / option-like host
        ("ssh://", "the host name is empty"),
        ("ssh://:2222", "the host name is empty"),
        (
            "ssh://-oProxyCommand=x",
            "the host name starts with `-`, which ssh would read as an option",
        ),
        (
            "ssh://user@-bad",
            "the host name starts with `-`, which ssh would read as an option",
        ),
        // Bracketed or raw IPv6 in URI
        (
            "ssh://[::1]",
            "bracketed IPv6 addresses are not supported in ssh:// URIs; use ~/.ssh/config instead",
        ),
        (
            "ssh://[::1]:2222",
            "bracketed IPv6 addresses are not supported in ssh:// URIs; use ~/.ssh/config instead",
        ),
        ("ssh://::1", "it contains more than one `:`"),
        // Invalid port
        (
            "ssh://mac:",
            "the port must be a number between 1 and 65535",
        ),
        (
            "ssh://mac:0",
            "the port must be a number between 1 and 65535",
        ),
        (
            "ssh://mac:65536",
            "the port must be a number between 1 and 65535",
        ),
        (
            "ssh://mac:abc",
            "the port must be a number between 1 and 65535",
        ),
        (
            "ssh://mac:+22",
            "the port must be a number between 1 and 65535",
        ),
        ("ssh://mac:22:22", "it contains more than one `:`"),
    ];

    #[test]
    fn rejects_invalid_ssh_uris_from_flag_and_config() {
        for &(bad, expected_why) in INVALID_SSH_URI_CASES {
            let overrides = Overrides {
                host: Some(bad.into()),
                local: false,
            };
            let err = resolve_mode(
                &Config::default(),
                path(),
                &overrides,
                Platform::Other,
                &no_imsg,
            )
            .unwrap_err();
            match &err {
                ConfigError::BadHost { origin, why } => {
                    assert_eq!(origin, "--host", "{bad:?}");
                    assert_eq!(*why, expected_why, "{bad:?}");
                }
                other => panic!("expected BadHost for flag {bad:?}, got {other:?}"),
            }

            let config = parse(&format!("[ssh]\nhost = {bad:?}\n")).unwrap();
            let err = resolve_mode(
                &config,
                path(),
                &Overrides::default(),
                Platform::Other,
                &no_imsg,
            )
            .unwrap_err();
            match &err {
                ConfigError::BadHost { origin, why } => {
                    assert_eq!(
                        *origin,
                        format!("[ssh].host in {}", path().display()),
                        "{bad:?}"
                    );
                    assert_eq!(*why, expected_why, "{bad:?}");
                }
                other => panic!("expected BadHost for config {bad:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_invalid_plain_user_host_destinations() {
        let cases = [
            (
                "user@-host",
                "the host name starts with `-`, which ssh would read as an option",
            ),
            (
                "a@b@-host",
                "the host name starts with `-`, which ssh would read as an option",
            ),
            ("@mac", "the user before `@` is empty"),
            ("user@", "the host name is empty"),
        ];
        for (bad, expected_why) in cases {
            let overrides = Overrides {
                host: Some(bad.into()),
                local: false,
            };
            let err = resolve_mode(
                &Config::default(),
                path(),
                &overrides,
                Platform::Other,
                &no_imsg,
            )
            .unwrap_err();
            match &err {
                ConfigError::BadHost { origin, why } => {
                    assert_eq!(origin, "--host", "{bad:?}");
                    assert_eq!(*why, expected_why, "{bad:?}");
                }
                other => panic!("expected BadHost for {bad:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_invalid_imsg_path_and_allows_spaces() {
        let with_space =
            parse("[ssh]\nhost = \"mac\"\nimsg_path = \"/opt/my imsg/imsg\"\n").unwrap();
        let mode = resolve_mode(
            &with_space,
            path(),
            &Overrides::default(),
            Platform::Other,
            &no_imsg,
        )
        .unwrap();
        assert_eq!(
            mode,
            Mode::Ssh {
                host: "mac".into(),
                imsg_path: "/opt/my imsg/imsg".into(),
            }
        );

        let cases = [
            ("", "it is empty"),
            ("   ", "it is empty"),
            ("/opt/imsg\n", "it contains a control character"),
            ("/opt/imsg\0", "it contains a control character"),
        ];
        for (bad, expected_why) in cases {
            let config = Config {
                ssh: Some(SshConfig {
                    host: "mac".into(),
                    imsg_path: bad.into(),
                }),
                ..Config::default()
            };
            let err = resolve_mode(
                &config,
                path(),
                &Overrides::default(),
                Platform::Other,
                &no_imsg,
            )
            .unwrap_err();
            match &err {
                ConfigError::BadImsgPath { config_path, why } => {
                    assert_eq!(config_path, path(), "{bad:?}");
                    assert_eq!(*why, expected_why, "{bad:?}");
                }
                other => panic!("expected BadImsgPath for {bad:?}, got {other:?}"),
            }
            assert!(err.to_string().contains("[ssh].imsg_path"), "{err}");
        }
    }

    #[test]
    fn a_mac_without_imsg_suggests_a_host() {
        let err = resolve_mode(
            &Config::default(),
            path(),
            &Overrides::default(),
            Platform::MacOs,
            &no_imsg,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::ImsgNotFound { .. }));
        let text = err.to_string();
        assert!(
            text.contains("/opt/homebrew/bin/imsg") && text.contains("[ssh].host"),
            "{text}"
        );
    }

    #[test]
    fn local_without_imsg_does_not_suggest_a_host() {
        // --local set the file's host aside, so pointing back at it would not help.
        let config = parse(FULL).unwrap();
        let local = Overrides {
            host: None,
            local: true,
        };
        let err = resolve_mode(&config, path(), &local, Platform::Other, &no_imsg).unwrap_err();
        assert!(matches!(err, ConfigError::ImsgNotFound { .. }));
        let text = err.to_string();
        assert!(
            text.contains("--local") && !text.contains("[ssh]"),
            "{text}"
        );
    }

    #[test]
    fn local_mode_falls_back_to_the_homebrew_path() {
        let find =
            |program: &str| (program == "/opt/homebrew/bin/imsg").then(|| PathBuf::from(program));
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
                imsg: "/opt/homebrew/bin/imsg".into()
            }
        );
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
        assert_eq!(default_open_command(Platform::Windows), "powershell.exe");
        assert_eq!(default_open_command(Platform::Other), "xdg-open");
    }

    #[test]
    fn photo_and_cache_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let missing = load(&dir.path().join("none.toml")).unwrap();
        let v1_only = parse(FULL).unwrap();

        for config in [missing, v1_only] {
            assert_eq!(
                config.photos,
                PhotosConfig {
                    inline: true,
                    prefetch_max_mb: 10,
                }
            );
            assert_eq!(
                config.cache,
                CacheConfig {
                    max_age_days: 30,
                    max_mb: 1024,
                }
            );
        }
    }

    #[test]
    fn parses_photos_and_cache_sections() {
        let config = parse(
            r"
[photos]
inline = false
prefetch_max_mb = 25

[cache]
max_age_days = 14
max_mb = 512
",
        )
        .unwrap();
        assert_eq!(
            config.photos,
            PhotosConfig {
                inline: false,
                prefetch_max_mb: 25,
            }
        );
        assert_eq!(
            config.cache,
            CacheConfig {
                max_age_days: 14,
                max_mb: 512,
            }
        );
    }

    #[test]
    fn unknown_key_in_photos_or_cache_is_an_error() {
        for bad in ["[photos]\nqual = 80\n", "[cache]\nmax_gb = 2\n"] {
            let err = parse(bad).unwrap_err();
            assert!(matches!(err, ConfigError::Parse { .. }), "{bad:?}");
        }
    }

    #[test]
    fn parses_message_style_options() {
        let rail = parse("[ui]\nmessage_style = \"rail\"\n").unwrap();
        assert_eq!(rail.ui.message_style, MessageStyle::Rail);

        let boxed = parse("[ui]\nmessage_style = \"box\"\n").unwrap();
        assert_eq!(boxed.ui.message_style, MessageStyle::Box);

        for bad in [
            "[ui]\nmessage_style = \"bubble\"\n",
            "[ui]\nmessage_style = \"Box\"\n",
        ] {
            let err = parse(bad).unwrap_err();
            assert!(matches!(err, ConfigError::Parse { .. }), "{bad:?}");
        }
    }
}
