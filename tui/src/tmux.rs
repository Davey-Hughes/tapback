use std::ffi::OsString;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use ratatui_image::picker::ProtocolType;

/// Timeout in milliseconds for the startup stdio terminal capability query, matching
/// `QueryStdioOptions::timeout_ms`.
pub const QUERY_TIMEOUT_MS: i32 = 1000;

/// Returns whether tapback should draw inline photos with `protocol`.
///
/// Kitty graphics work directly or through tmux passthrough; Sixel and iTerm2 only work outside
/// tmux; Halfblocks are rejected so non-graphics terminals fall back to placeholder lines.
pub fn accepts_protocol(protocol: ProtocolType, in_tmux: bool) -> bool {
    match protocol {
        ProtocolType::Kitty => true,
        ProtocolType::Sixel | ProtocolType::Iterm2 => !in_tmux,
        ProtocolType::Halfblocks => false,
    }
}

/// Runs `tmux` subcommands and returns trimmed stdout on exit 0.
pub trait Tmux: Send + Sync {
    fn run(&self, args: &[&str]) -> Option<String>;
}

/// Real `tmux` runner backed by `std::process::Command`.
pub struct CommandTmux;

impl Tmux for CommandTmux {
    fn run(&self, args: &[&str]) -> Option<String> {
        let output = Command::new("tmux")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8(output.stdout).ok()?;
        Some(stdout.trim().to_owned())
    }
}

/// tmux environment variables inspected once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxEnv {
    pub in_tmux: bool,
    pub pane_id: Option<String>,
}

impl TmuxEnv {
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    fn from_lookup(mut lookup: impl FnMut(&str) -> Option<OsString>) -> Self {
        let in_tmux = lookup("TMUX").is_some_and(|val| !val.is_empty());
        let pane_id = lookup("TMUX_PANE")
            .and_then(|val| val.into_string().ok())
            .filter(|val| !val.is_empty());
        Self { in_tmux, pane_id }
    }
}

struct Restore {
    tmux: Arc<dyn Tmux>,
    pane_id: String,
    original: String,
}

impl Restore {
    fn run(self) {
        if self.original.is_empty() {
            let _ = self
                .tmux
                .run(&["set", "-pu", "-t", &self.pane_id, "allow-passthrough"]);
        } else {
            let _ = self.tmux.run(&[
                "set",
                "-p",
                "-t",
                &self.pane_id,
                "allow-passthrough",
                &self.original,
            ]);
        }
    }
}

struct RestoreOnDrop(Option<Restore>);

impl Drop for RestoreOnDrop {
    fn drop(&mut self) {
        if let Some(restore) = self.0.take() {
            restore.run();
        }
    }
}

/// Restores tapback's pane `allow-passthrough` setting at most once on drop or panic.
pub struct TmuxGuard {
    restore: Arc<Mutex<Option<Restore>>>,
}

impl TmuxGuard {
    pub fn noop() -> Self {
        Self {
            restore: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns a handle for the panic hook so a panic restores tmux before exiting even if the
    /// guard has not been dropped yet.
    pub fn restore_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let restore = Arc::clone(&self.restore);
        Arc::new(move || run_restore(&restore))
    }
}

impl Drop for TmuxGuard {
    fn drop(&mut self) {
        run_restore(&self.restore);
    }
}

fn run_restore(slot: &Mutex<Option<Restore>>) {
    let restore = match slot.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    if let Some(restore) = restore {
        restore.run();
    }
}

/// Temporarily enables `allow-passthrough` on tapback's tmux pane while running `probe`, returning
/// the probe result alongside a `TmuxGuard` that restores the pane's original setting on drop.
pub fn probe_with_passthrough<T>(
    tmux: Arc<dyn Tmux>,
    env: &TmuxEnv,
    probe: impl FnOnce() -> T,
) -> (T, TmuxGuard) {
    let Some(pane_id) = env.pane_id.as_deref().filter(|_| env.in_tmux) else {
        return (probe(), TmuxGuard::noop());
    };

    let Some(own) = tmux.run(&["show", "-pv", "-t", pane_id, "allow-passthrough"]) else {
        return (probe(), TmuxGuard::noop());
    };
    let Some(effective) = tmux.run(&["show", "-pvA", "-t", pane_id, "allow-passthrough"]) else {
        return (probe(), TmuxGuard::noop());
    };

    let focused_restore = tmux
        .run(&["display", "-p", "#{pane_id}"])
        .filter(|focused| !focused.is_empty() && focused != pane_id)
        .and_then(|focused| {
            tmux.run(&["show", "-pv", "-t", &focused, "allow-passthrough"])
                .map(|original| Restore {
                    tmux: Arc::clone(&tmux),
                    pane_id: focused,
                    original,
                })
        });

    let (guard, own_after_probe) = if effective == "on" || effective == "all" {
        // `ratatui-image`'s probe unconditionally runs `tmux set -p allow-passthrough on`, which
        // overwrites pane-local `all` or pins a pane-local `on` over an inherited setting. Restore
        // `own` right after probing unless the pane was already explicitly set to `on`.
        let post_probe = (own != "on").then(|| Restore {
            tmux: Arc::clone(&tmux),
            pane_id: pane_id.to_owned(),
            original: own,
        });
        (TmuxGuard::noop(), RestoreOnDrop(post_probe))
    } else {
        let _ = tmux.run(&["set", "-p", "-t", pane_id, "allow-passthrough", "on"]);
        (
            TmuxGuard {
                restore: Arc::new(Mutex::new(Some(Restore {
                    tmux,
                    pane_id: pane_id.to_owned(),
                    original: own,
                }))),
            },
            RestoreOnDrop(None),
        )
    };

    let focused_guard = RestoreOnDrop(focused_restore);
    let result = probe();
    drop(focused_guard);
    drop(own_after_probe);
    (result, guard)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::panic::{self, AssertUnwindSafe};
    use std::sync::{Arc, Mutex};

    use ratatui_image::picker::ProtocolType;

    use super::*;

    #[derive(Default)]
    struct FakeTmux {
        calls: Mutex<Vec<Vec<String>>>,
        replies: Mutex<HashMap<Vec<String>, Option<String>>>,
    }

    impl FakeTmux {
        fn new() -> Self {
            Self::default()
        }

        fn reply(&self, args: &[&str], output: Option<&str>) {
            let key = args.iter().map(|s| (*s).to_owned()).collect();
            self.replies
                .lock()
                .unwrap()
                .insert(key, output.map(str::to_owned));
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }

        fn set_calls(&self) -> Vec<Vec<String>> {
            self.calls()
                .into_iter()
                .filter(|args| args.first().map(String::as_str) == Some("set"))
                .collect()
        }
    }

    impl Tmux for FakeTmux {
        fn run(&self, args: &[&str]) -> Option<String> {
            let key: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            self.calls.lock().unwrap().push(key.clone());
            self.replies.lock().unwrap().get(&key).cloned().flatten()
        }
    }

    fn env_in_tmux(pane: &str) -> TmuxEnv {
        TmuxEnv {
            in_tmux: true,
            pane_id: Some(pane.to_owned()),
        }
    }

    #[test]
    fn accepts_protocol_filters_by_tmux() {
        assert!(accepts_protocol(ProtocolType::Kitty, false));
        assert!(accepts_protocol(ProtocolType::Kitty, true));

        assert!(accepts_protocol(ProtocolType::Sixel, false));
        assert!(!accepts_protocol(ProtocolType::Sixel, true));

        assert!(accepts_protocol(ProtocolType::Iterm2, false));
        assert!(!accepts_protocol(ProtocolType::Iterm2, true));

        assert!(!accepts_protocol(ProtocolType::Halfblocks, false));
        assert!(!accepts_protocol(ProtocolType::Halfblocks, true));
    }

    #[test]
    fn passthrough_unset_sets_on_and_restores_with_u() {
        let tmux = Arc::new(FakeTmux::new());
        tmux.reply(&["show", "-pv", "-t", "%1", "allow-passthrough"], Some(""));
        tmux.reply(
            &["show", "-pvA", "-t", "%1", "allow-passthrough"],
            Some("off"),
        );
        tmux.reply(&["display", "-p", "#{pane_id}"], Some("%1"));

        let mut during_probe = Vec::new();
        let ((), guard) = probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {
            during_probe = tmux.set_calls();
        });
        assert_eq!(
            during_probe,
            vec![vec!["set", "-p", "-t", "%1", "allow-passthrough", "on"]]
        );
        assert_eq!(tmux.set_calls(), during_probe);

        drop(guard);
        assert_eq!(
            tmux.set_calls(),
            vec![
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "on"],
                vec!["set", "-pu", "-t", "%1", "allow-passthrough"],
            ]
        );
    }

    #[test]
    fn passthrough_explicit_off_restores_off() {
        let tmux = Arc::new(FakeTmux::new());
        tmux.reply(
            &["show", "-pv", "-t", "%1", "allow-passthrough"],
            Some("off"),
        );
        tmux.reply(
            &["show", "-pvA", "-t", "%1", "allow-passthrough"],
            Some("off"),
        );
        tmux.reply(&["display", "-p", "#{pane_id}"], Some("%1"));

        let ((), guard) = probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {});
        drop(guard);

        assert_eq!(
            tmux.set_calls(),
            vec![
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "on"],
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "off"],
            ]
        );
    }

    #[test]
    fn passthrough_explicit_on_makes_no_change() {
        let tmux = Arc::new(FakeTmux::new());
        tmux.reply(
            &["show", "-pv", "-t", "%1", "allow-passthrough"],
            Some("on"),
        );
        tmux.reply(
            &["show", "-pvA", "-t", "%1", "allow-passthrough"],
            Some("on"),
        );
        tmux.reply(&["display", "-p", "#{pane_id}"], Some("%1"));

        let ((), guard) = probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {});
        assert_eq!(tmux.set_calls(), Vec::<Vec<String>>::new());
        drop(guard);
        assert_eq!(tmux.set_calls(), Vec::<Vec<String>>::new());
    }

    #[test]
    fn passthrough_all_or_inherited_restores_own_after_probe_and_on_panic() {
        for (own, effective, expected_restore) in [
            (
                "",
                "on",
                vec!["set", "-pu", "-t", "%1", "allow-passthrough"],
            ),
            (
                "",
                "all",
                vec!["set", "-pu", "-t", "%1", "allow-passthrough"],
            ),
            (
                "all",
                "all",
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "all"],
            ),
        ] {
            let tmux = Arc::new(FakeTmux::new());
            tmux.reply(&["show", "-pv", "-t", "%1", "allow-passthrough"], Some(own));
            tmux.reply(
                &["show", "-pvA", "-t", "%1", "allow-passthrough"],
                Some(effective),
            );
            tmux.reply(&["display", "-p", "#{pane_id}"], Some("%1"));

            let mut during_probe = Vec::new();
            let ((), guard) = probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {
                during_probe = tmux.set_calls();
            });
            assert_eq!(during_probe, Vec::<Vec<String>>::new());
            assert_eq!(tmux.set_calls(), vec![expected_restore.clone()]);
            drop(guard);
            assert_eq!(tmux.set_calls(), vec![expected_restore.clone()]);

            // Panic inside probe still restores `own`.
            let tmux = Arc::new(FakeTmux::new());
            tmux.reply(&["show", "-pv", "-t", "%1", "allow-passthrough"], Some(own));
            tmux.reply(
                &["show", "-pvA", "-t", "%1", "allow-passthrough"],
                Some(effective),
            );
            tmux.reply(&["display", "-p", "#{pane_id}"], Some("%1"));

            let res = panic::catch_unwind(AssertUnwindSafe(|| {
                probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {
                    panic!("synthetic probe panic");
                });
            }));
            assert!(res.is_err());
            assert_eq!(tmux.set_calls(), vec![expected_restore]);
        }
    }

    #[test]
    fn old_tmux_failing_show_makes_no_change() {
        for own in [None, Some("off")] {
            let tmux = Arc::new(FakeTmux::new());
            tmux.reply(&["show", "-pv", "-t", "%1", "allow-passthrough"], own);
            tmux.reply(&["show", "-pvA", "-t", "%1", "allow-passthrough"], None);

            let mut probed = false;
            let ((), guard) = probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {
                probed = true;
            });
            assert!(probed);
            assert!(guard.restore.lock().unwrap().is_none());
            assert_eq!(tmux.set_calls(), Vec::<Vec<String>>::new());
            drop(guard);
            assert_eq!(tmux.set_calls(), Vec::<Vec<String>>::new());
        }
    }

    #[test]
    fn restores_other_focused_pane_and_own_pane_on_fallback_and_drop() {
        let tmux = Arc::new(FakeTmux::new());
        tmux.reply(
            &["show", "-pv", "-t", "%1", "allow-passthrough"],
            Some("off"),
        );
        tmux.reply(
            &["show", "-pvA", "-t", "%1", "allow-passthrough"],
            Some("off"),
        );
        tmux.reply(&["display", "-p", "#{pane_id}"], Some("%2"));
        tmux.reply(&["show", "-pv", "-t", "%2", "allow-passthrough"], Some(""));

        let ((), guard) = probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {});
        // Focused pane %2 is restored immediately after probe, while %1 remains armed until drop/handle.
        assert_eq!(
            tmux.set_calls(),
            vec![
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "on"],
                vec!["set", "-pu", "-t", "%2", "allow-passthrough"],
            ]
        );

        let restore = guard.restore_handle();
        restore();
        restore();
        drop(guard);
        assert_eq!(
            tmux.set_calls(),
            vec![
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "on"],
                vec!["set", "-pu", "-t", "%2", "allow-passthrough"],
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "off"],
            ]
        );

        // Panic inside probe also restores %2 and %1.
        let tmux = Arc::new(FakeTmux::new());
        tmux.reply(
            &["show", "-pv", "-t", "%1", "allow-passthrough"],
            Some("off"),
        );
        tmux.reply(
            &["show", "-pvA", "-t", "%1", "allow-passthrough"],
            Some("off"),
        );
        tmux.reply(&["display", "-p", "#{pane_id}"], Some("%2"));
        tmux.reply(
            &["show", "-pv", "-t", "%2", "allow-passthrough"],
            Some("off"),
        );

        let res = panic::catch_unwind(AssertUnwindSafe(|| {
            probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {
                panic!("synthetic probe panic");
            });
        }));
        assert!(res.is_err());
        assert_eq!(
            tmux.set_calls(),
            vec![
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "on"],
                vec!["set", "-p", "-t", "%2", "allow-passthrough", "off"],
                vec!["set", "-p", "-t", "%1", "allow-passthrough", "off"],
            ]
        );
    }

    #[test]
    fn restores_other_focused_pane_when_own_already_allows_passthrough() {
        for (own, effective, focused_own, expected_restores) in [
            (
                "on",
                "on",
                "",
                vec![vec!["set", "-pu", "-t", "%2", "allow-passthrough"]],
            ),
            (
                "",
                "on",
                "",
                vec![
                    vec!["set", "-pu", "-t", "%2", "allow-passthrough"],
                    vec!["set", "-pu", "-t", "%1", "allow-passthrough"],
                ],
            ),
            (
                "all",
                "all",
                "off",
                vec![
                    vec!["set", "-p", "-t", "%2", "allow-passthrough", "off"],
                    vec!["set", "-p", "-t", "%1", "allow-passthrough", "all"],
                ],
            ),
        ] {
            let tmux = Arc::new(FakeTmux::new());
            tmux.reply(&["show", "-pv", "-t", "%1", "allow-passthrough"], Some(own));
            tmux.reply(
                &["show", "-pvA", "-t", "%1", "allow-passthrough"],
                Some(effective),
            );
            tmux.reply(&["display", "-p", "#{pane_id}"], Some("%2"));
            tmux.reply(
                &["show", "-pv", "-t", "%2", "allow-passthrough"],
                Some(focused_own),
            );

            let mut during_probe = Vec::new();
            let ((), guard) = probe_with_passthrough(tmux.clone(), &env_in_tmux("%1"), || {
                during_probe = tmux.set_calls();
            });
            assert_eq!(during_probe, Vec::<Vec<String>>::new());
            assert_eq!(tmux.set_calls(), expected_restores);

            drop(guard);
            assert_eq!(tmux.set_calls(), expected_restores);
        }
    }

    #[test]
    fn outside_tmux_or_missing_pane_skips_tmux_calls() {
        for env in [
            TmuxEnv {
                in_tmux: false,
                pane_id: Some("%1".to_owned()),
            },
            TmuxEnv {
                in_tmux: true,
                pane_id: None,
            },
        ] {
            let tmux = Arc::new(FakeTmux::new());
            let (val, guard) = probe_with_passthrough(tmux.clone(), &env, || 42);
            assert_eq!(val, 42);
            assert_eq!(tmux.calls(), Vec::<Vec<String>>::new());
            drop(guard);
            assert_eq!(tmux.calls(), Vec::<Vec<String>>::new());
        }
    }

    #[test]
    fn tmux_env_ignores_empty_vars() {
        let env = TmuxEnv::from_lookup(|name| match name {
            "TMUX" | "TMUX_PANE" => Some(OsString::from("")),
            _ => None,
        });
        assert_eq!(
            env,
            TmuxEnv {
                in_tmux: false,
                pane_id: None,
            }
        );

        let env = TmuxEnv::from_lookup(|name| match name {
            "TMUX" => Some(OsString::from("/tmp/tmux-1000/default,123,0")),
            "TMUX_PANE" => Some(OsString::from("%7")),
            _ => None,
        });
        assert_eq!(
            env,
            TmuxEnv {
                in_tmux: true,
                pane_id: Some("%7".to_owned()),
            }
        );
    }
}
