//! Converting image attachments into cached JPEG previews for inline display.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::iter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::attach::{
    WINDOWS_MAX_PATH, cache_name, check_exit, copy_from, create_private, file_room,
    fitted_with_suffix, last_line, put_in_place, unique_part_path,
};
use crate::imsg::child::{CommandSpawner, sh_quote, ssh_command};

/// Longest side of a generated preview image in pixels.
pub const PREVIEW_MAX_PX: u32 = 1024;
/// JPEG quality passed to `sips` when generating previews.
pub const PREVIEW_JPEG_QUALITY: u8 = 80;

/// Converts a photo attachment into a JPEG preview file.
pub trait PreviewConverter: Send + Sync {
    /// Writes a JPEG preview of `source` into `part`, which must not exist yet when a local tool
    /// writes via `--out`.
    ///
    /// # Errors
    /// Fails when conversion cannot run or fails to produce the preview.
    fn convert(&self, source: &str, part: &Path) -> io::Result<()>;
}

/// Converts photos on a remote Mac over ssh using `sips` and streams the JPEG back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshPreviewConverter {
    host: String,
}

impl SshPreviewConverter {
    /// Creates a converter that runs `sips` on `host` over ssh.
    #[must_use]
    pub fn new(host: &str) -> Self {
        Self {
            host: host.to_owned(),
        }
    }
}

impl PreviewConverter for SshPreviewConverter {
    fn convert(&self, source: &str, part: &Path) -> io::Result<()> {
        let ssh = preview_command(&self.host, source);
        let mut file = File::create(part)?;
        copy_from(
            Command::new(&ssh.program).args(&ssh.args),
            &mut file,
            &mut |_| {},
        )
    }
}

/// Converts photos on the local Mac using `sips`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalPreviewConverter;

impl PreviewConverter for LocalPreviewConverter {
    fn convert(&self, source: &str, part: &Path) -> io::Result<()> {
        run_quiet(
            Command::new("sips")
                .args(local_sips_flags(source))
                .arg(part),
        )
    }
}

fn run_quiet(command: &mut Command) -> io::Result<()> {
    // No stdio: sips writes progress to stdout and should never touch the terminal.
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let detail = child.stderr.take().and_then(last_line);
    let status = child.wait()?;
    check_exit(status, detail)
}

/// Where the JPEG preview of attachment `index` of message `message_guid` is cached:
/// `<cache_dir>/previews/<guid>-<index>.jpg`.
#[must_use]
pub fn preview_cache_path(cache_dir: &Path, message_guid: &str, index: usize) -> PathBuf {
    preview_cache_path_with_budget(
        cache_dir,
        message_guid,
        index,
        cfg!(windows).then_some(WINDOWS_MAX_PATH),
    )
}

pub(crate) fn preview_cache_path_with_budget(
    cache_dir: &Path,
    message_guid: &str,
    index: usize,
    max_path: Option<usize>,
) -> PathBuf {
    let guid = cache_name(message_guid, "message");
    let suffix = format!("-{index}.jpg");
    let parent = cache_dir.join("previews");
    let room = file_room(&parent, max_path);
    let file_name = fitted_with_suffix(&guid, &suffix, room);
    parent.join(file_name)
}

/// The ssh command line that converts `remote` to a JPEG preview on `host` and streams it to
/// stdout.
#[must_use]
pub fn ssh_preview_argv(host: &str, remote: &str) -> Vec<String> {
    let ssh = preview_command(host, remote);
    iter::once(ssh.program).chain(ssh.args).collect()
}

fn preview_command(host: &str, remote: &str) -> CommandSpawner {
    // `XXXXXX` sits at the end for macOS BSD `mktemp`, and `remote` is passed as `$1` via
    // `sh_quote` so no single quotes or expansions appear inside the inner `sh -c` body.
    // Signal traps remove `$tmp` and exit immediately so a dropped ssh connection cannot leak
    // temp files on the Mac.
    let script = format!(
        "sh -c 'tmp=$(mktemp \"${{TMPDIR:-/tmp}}/tapback.XXXXXX\") || exit 1; \
         trap \"rm -f -- \\\"\\$tmp\\\"\" EXIT; \
         trap \"rm -f -- \\\"\\$tmp\\\"; exit 1\" HUP INT TERM PIPE; \
         sips -s format jpeg -s formatOptions {PREVIEW_JPEG_QUALITY} -Z {PREVIEW_MAX_PX} \"$1\" --out \"$tmp\" >/dev/null && cat -- \"$tmp\"' _ {}",
        sh_quote(remote)
    );
    ssh_command(host, &script)
}

fn local_sips_flags(source: &str) -> [String; 10] {
    [
        "-s".to_owned(),
        "format".to_owned(),
        "jpeg".to_owned(),
        "-s".to_owned(),
        "formatOptions".to_owned(),
        PREVIEW_JPEG_QUALITY.to_string(),
        "-Z".to_owned(),
        PREVIEW_MAX_PX.to_string(),
        source.to_owned(),
        "--out".to_owned(),
    ]
}

/// The `sips` command line that converts `source` to a JPEG preview at `dest`.
#[must_use]
pub fn local_preview_argv(source: &str, dest: &Path) -> Vec<String> {
    iter::once("sips".to_owned())
        .chain(local_sips_flags(source))
        .chain(iter::once(dest.to_string_lossy().into_owned()))
        .collect()
}

/// Converts `source` to `dest` with `converter` via a unique part file beside `dest`, then renames
/// it into place. `part` is not pre-created so local tools can write to a fresh `--out` path.
///
/// # Errors
/// Fails when conversion fails, produces an empty file, or the cache cannot be written. No part
/// file is left behind.
pub(crate) fn preview_into(
    converter: &dyn PreviewConverter,
    source: &str,
    dest: &Path,
) -> io::Result<()> {
    if let Some(folder) = dest.parent() {
        create_private(folder)?;
    }
    let part = unique_part_path(dest);
    let outcome = (|| {
        converter.convert(source, &part)?;
        // Windows FlushFileBuffers (`sync_all`) requires write access, and `fs::rename` fails if
        // the file handle is still open.
        let file = OpenOptions::new().read(true).write(true).open(&part)?;
        if file.metadata()?.len() == 0 {
            return Err(io::Error::other(
                "preview conversion produced an empty file",
            ));
        }
        // On disk before the rename, so a crash cannot leave a short file that looks whole.
        file.sync_all()?;
        drop(file);
        put_in_place(&part, dest)
    })();
    // Always remove our unique part file after a failure, empty output, or lost race.
    let _ = fs::remove_file(&part);
    outcome
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;

    /// The longest leading `.` plus `.<pid>.<n>.part` a preview write can add to the cache file name.
    const LONGEST_PART: &str = "..4294967295.18446744073709551615.part";

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn preview_cache_path_sanitizes_and_fits_long_guid() {
        let cache = Path::new("/synthetic/cache");
        assert_eq!(
            preview_cache_path(cache, "MSG-0003", 0),
            Path::new("/synthetic/cache/previews/MSG-0003-0.jpg")
        );
        assert_eq!(
            preview_cache_path(cache, "../..", 2),
            Path::new("/synthetic/cache/previews/message-2.jpg")
        );
        assert_eq!(
            preview_cache_path(cache, ".a/../b", 1),
            Path::new("/synthetic/cache/previews/a..b-1.jpg")
        );

        let long_guid = "é".repeat(150);
        let path0 = preview_cache_path(cache, &long_guid, 0);
        let path1 = preview_cache_path(cache, &long_guid, 1);
        assert_ne!(path0, path1);
        for (path, suffix) in [(&path0, "-0.jpg"), (&path1, "-1.jpg")] {
            assert_eq!(path.parent(), Some(Path::new("/synthetic/cache/previews")));
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(
                name.len() + LONGEST_PART.len() <= 255,
                "{} bytes: {name}",
                name.len()
            );
            assert!(name.ends_with(suffix), "{name}");
        }
    }

    #[test]
    fn preview_cache_path_sanitizes_windows_chars_and_respects_budget() {
        let cache = Path::new("/synthetic/cache");
        assert_eq!(
            preview_cache_path(cache, "p:0/MSG-0003", 0),
            Path::new("/synthetic/cache/previews/p0MSG-0003-0.jpg")
        );
        assert_eq!(
            preview_cache_path(cache, "CON", 1),
            Path::new("/synthetic/cache/previews/_CON-1.jpg")
        );

        let win_cache = Path::new("/Users/example/AppData/Local/tapback/cache");
        let long_guid = "é".repeat(150);
        let p0 = preview_cache_path_with_budget(win_cache, &long_guid, 0, Some(259));
        let p1 = preview_cache_path_with_budget(win_cache, &long_guid, 1, Some(259));
        assert_ne!(p0, p1);
        for (dest, suffix) in [(&p0, "-0.jpg"), (&p1, "-1.jpg")] {
            let part_len = unique_part_path(dest).to_string_lossy().len();
            assert!(part_len <= 259, "part length {part_len} > 259: {dest:?}");
            let name = dest.file_name().unwrap().to_str().unwrap();
            assert!(name.ends_with(suffix), "{name}");
            assert!(!name.ends_with([' ', '.']), "{name}");
        }

        let ultra_deep = PathBuf::from(format!("/{}", "d".repeat(260)));
        let dest_ultra = preview_cache_path_with_budget(&ultra_deep, "a...b", 0, Some(259));
        let ultra_name = dest_ultra.file_name().unwrap().to_str().unwrap();
        assert_ne!(ultra_name, "");
        assert!(!ultra_name.ends_with([' ', '.']), "{ultra_name}");

        let dest_blank = preview_cache_path_with_budget(&ultra_deep, "  a", 0, Some(259));
        let blank_name = dest_blank.file_name().unwrap().to_str().unwrap();
        assert_ne!(blank_name, "");
        assert!(!blank_name.ends_with([' ', '.']), "{blank_name}");
    }

    #[cfg(unix)]
    #[test]
    fn ssh_preview_argv_quotes_special_characters() {
        use std::os::unix::fs::PermissionsExt;

        let remote = "/Users/example/Library/Messages/Attachments/ab/it's $HOME \"a\"\nb.heic";
        let argv = ssh_preview_argv("mac", remote);
        assert_eq!(
            &argv[..argv.len() - 1],
            [
                "ssh",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ControlMaster=no",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                "mac",
            ]
        );
        let remote_script = argv.last().unwrap();
        let expected_script = "sh -c 'tmp=$(mktemp \"${TMPDIR:-/tmp}/tapback.XXXXXX\") || exit 1; \
            trap \"rm -f -- \\\"\\$tmp\\\"\" EXIT; \
            trap \"rm -f -- \\\"\\$tmp\\\"; exit 1\" HUP INT TERM PIPE; \
            sips -s format jpeg -s formatOptions 80 -Z 1024 \"$1\" --out \"$tmp\" >/dev/null && cat -- \"$tmp\"' \
            _ '/Users/example/Library/Messages/Attachments/ab/it'\\''s $HOME \"a\"\nb.heic'";
        assert_eq!(remote_script, expected_script);

        // Execute the remote script locally with a stub `sips` in PATH to verify `$1` survives
        // quoting verbatim (no `$HOME` expansion, quotes/newlines intact) and temp file cleanup.
        let sandbox = tempfile::tempdir().unwrap();
        let bin_dir = sandbox.path().join("bin");
        let tmp_dir = sandbox.path().join("tmp");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&tmp_dir).unwrap();
        let recorded_src = sandbox.path().join("recorded_src");
        let stub_sips = bin_dir.join("sips");
        fs::write(
            &stub_sips,
            format!(
                "#!/bin/sh\nshift 8\nprintf '%s' \"$1\" > '{}'\nprintf 'synthetic jpeg' > \"$3\"\necho 'sips stdout noise'\n",
                recorded_src.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&stub_sips).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&stub_sips, perms).unwrap();

        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("sh")
            .args(["-c", remote_script])
            .env("PATH", path_env)
            .env("TMPDIR", &tmp_dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"synthetic jpeg");
        assert_eq!(fs::read_to_string(&recorded_src).unwrap(), remote);
        assert_eq!(entries(&tmp_dir), Vec::<String>::new());

        // Signal termination (SIGTERM) cleans up the remote temp file and aborts before `cat`.
        fs::write(&stub_sips, "#!/bin/sh\nkill -TERM $PPID\nexit 0\n").unwrap();
        let output = Command::new("sh")
            .args(["-c", remote_script])
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin_dir.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("TMPDIR", &tmp_dir)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"");
        assert_eq!(entries(&tmp_dir), Vec::<String>::new());
    }

    #[test]
    fn local_preview_argv_is_exact() {
        let argv = local_preview_argv(
            "/Users/example/Library/Messages/Attachments/ab/IMG_0001.heic",
            Path::new("/cache/previews/MSG-0003-0.jpg.12.0.part"),
        );
        assert_eq!(
            argv,
            [
                "sips",
                "-s",
                "format",
                "jpeg",
                "-s",
                "formatOptions",
                "80",
                "-Z",
                "1024",
                "/Users/example/Library/Messages/Attachments/ab/IMG_0001.heic",
                "--out",
                "/cache/previews/MSG-0003-0.jpg.12.0.part",
            ]
        );
    }

    #[cfg(unix)]
    fn shell_cmd(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(windows)]
    fn shell_cmd(script: &str) -> Command {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        command
    }

    #[test]
    fn run_quiet_reports_stderr_on_failure() {
        #[cfg(unix)]
        let mut ok_cmd = shell_cmd("echo ignored stdout");
        #[cfg(windows)]
        let mut ok_cmd = shell_cmd("[Console]::WriteLine('ignored stdout')");
        run_quiet(&mut ok_cmd).unwrap();

        #[cfg(unix)]
        let mut fail_cmd =
            shell_cmd("echo 'first line' >&2; echo 'sips: cannot open' >&2; echo >&2; exit 1");
        #[cfg(windows)]
        let mut fail_cmd = shell_cmd(
            "[Console]::Error.WriteLine('first line'); [Console]::Error.WriteLine('sips: cannot open'); [Console]::Error.WriteLine(''); exit 1",
        );
        let err = run_quiet(&mut fail_cmd).unwrap_err();
        assert_eq!(err.to_string(), "sips: cannot open (exit 1)");

        let err = run_quiet(&mut shell_cmd("exit 2")).unwrap_err();
        assert_eq!(err.to_string(), "exit 2");
    }

    struct StubConverter {
        bytes: &'static [u8],
        fail: bool,
        barrier: Option<Arc<Barrier>>,
    }

    impl PreviewConverter for StubConverter {
        fn convert(&self, _source: &str, part: &Path) -> io::Result<()> {
            assert!(!part.exists(), "part must not be pre-created");
            fs::write(part, self.bytes)?;
            if let Some(barrier) = &self.barrier {
                barrier.wait();
            }
            if self.fail {
                return Err(io::Error::other("synthetic: convert failed"));
            }
            Ok(())
        }
    }

    #[test]
    fn preview_into_renames_atomically_and_cleans_up() {
        // Success: creates previews/ with 0o700 and leaves no .part file.
        let cache = tempfile::tempdir().unwrap();
        let dest = preview_cache_path(cache.path(), "MSG-0003", 0);
        let ok = StubConverter {
            bytes: b"synthetic jpeg",
            fail: false,
            barrier: None,
        };
        preview_into(&ok, "/remote/photo.heic", &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"synthetic jpeg");
        assert_eq!(entries(dest.parent().unwrap()), ["MSG-0003-0.jpg"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dest.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(format!("{:o}", mode & 0o777), "700");
        }

        // Error: returns Err and leaves no file.
        let dest_err = preview_cache_path(cache.path(), "MSG-ERR", 0);
        let fail = StubConverter {
            bytes: b"partial",
            fail: true,
            barrier: None,
        };
        let err = preview_into(&fail, "/remote/photo.heic", &dest_err).unwrap_err();
        assert_eq!(err.to_string(), "synthetic: convert failed");
        assert!(!dest_err.exists());
        assert_eq!(entries(dest.parent().unwrap()), ["MSG-0003-0.jpg"]);

        // Empty output: returns Err and leaves no file.
        let dest_empty = preview_cache_path(cache.path(), "MSG-EMPTY", 0);
        let empty = StubConverter {
            bytes: b"",
            fail: false,
            barrier: None,
        };
        let err = preview_into(&empty, "/remote/photo.heic", &dest_empty).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
        assert!(!dest_empty.exists());
        assert_eq!(entries(dest.parent().unwrap()), ["MSG-0003-0.jpg"]);

        // Concurrent conversions of the same preview both succeed.
        let dest_concurrent = preview_cache_path(cache.path(), "MSG-CONCURRENT", 0);
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let dest = dest_concurrent.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let conv = StubConverter {
                        bytes: b"concurrent jpeg",
                        fail: false,
                        barrier: Some(barrier),
                    };
                    preview_into(&conv, "/remote/photo.heic", &dest)
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        assert_eq!(fs::read(&dest_concurrent).unwrap(), b"concurrent jpeg");
        assert_eq!(
            entries(dest.parent().unwrap()),
            ["MSG-0003-0.jpg", "MSG-CONCURRENT-0.jpg"]
        );
    }
}
