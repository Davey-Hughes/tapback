//! Staging local files for `imsg`'s `send` RPC: directly in local mode, or streamed over SSH to a
//! private temporary directory on the Mac and cleaned up once `send` finishes.

use std::fs::{self, File};
use std::io::{self, Read};
use std::iter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use crate::attach::{check_exit, fitted, last_line, plain_name, wait_bounded};
use crate::imsg::child::{CommandSpawner, sh_quote, ssh_command};

/// Maximum file size accepted for staging and upload (100 MiB).
pub const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024;

/// Marker prefix required on any remote temporary directory removed by [`SshFileStager::cleanup`].
const TEMP_DIR_PREFIX: &str = "tapback-send.";
/// Maximum remote path line bytes accepted from the upload helper's stdout.
const MAX_STDOUT_BYTES: usize = 8192;
/// How long an upload child may outlive its closed stdin before it is killed.
const UPLOAD_EXIT_GRACE: Duration = Duration::from_secs(10);
/// How long a cleanup ssh command may run before it is killed.
const CLEANUP_GRACE: Duration = Duration::from_secs(10);
/// How long we wait for stdout/stderr reader threads to close after the child exits.
const PIPE_GRACE: Duration = Duration::from_secs(1);

/// Remote POSIX shell script that creates a private temporary directory, streams stdin into the
/// sanitized filename (`$1`), prints the resulting path, and removes the temp directory on failure
/// or signal.
const STAGE_SCRIPT: &str = concat!(
    "umask 077; ",
    r#"tmp=${TMPDIR:-/tmp}; "#,
    r#"dir=$(mktemp -d "${tmp%/}/tapback-send.XXXXXX") || exit 1; "#,
    r#"trap 'rm -rf -- "${dir:?}"; exit 1' HUP INT TERM PIPE; "#,
    r#"if cat > "$dir/$1"; then printf '%s\n' "$dir/$1"; else rc=$?; rm -rf -- "${dir:?}"; exit "$rc"; fi"#,
);

/// Remote POSIX shell script that removes a validated temporary directory passed as `$1`.
const CLEANUP_SCRIPT: &str = r#"rm -rf -- "${1:?}""#;

/// A local file prepared for `imsg`'s `send` RPC on the Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    /// Path on the Mac passed as the `file` argument to `imsg`'s `send` RPC.
    pub remote_path: String,
    /// Temporary directory created on the Mac to hold `remote_path`, if any. `None` in local mode
    /// so user files are never deleted.
    pub cleanup_dir: Option<String>,
}

/// Stages a local file so `imsg` on the Mac can read it, and cleans up any temporary upload copy.
pub trait FileStager: Send + Sync {
    /// Validates and stages `local_path`, returning the path on the Mac for `send`.
    ///
    /// # Errors
    /// Fails when `local_path` cannot be validated or uploaded.
    fn stage(&self, local_path: &Path) -> io::Result<StagedFile>;

    /// Removes any temporary directory created by [`Self::stage`]. Best-effort and never panics.
    fn cleanup(&self, staged: &StagedFile);
}

/// Stages local files without copying them; `cleanup` is a no-op so user files stay untouched.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LocalFileStager;

impl FileStager for LocalFileStager {
    fn stage(&self, local_path: &Path) -> io::Result<StagedFile> {
        let (canonical, _) = validate_local_file(local_path)?;
        let remote_path = canonical
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file path is not UTF-8"))?
            .to_owned();
        Ok(StagedFile {
            remote_path,
            cleanup_dir: None,
        })
    }

    fn cleanup(&self, _staged: &StagedFile) {}
}

/// Stages files to a remote Mac over SSH into a private temporary directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshFileStager {
    host: String,
}

impl SshFileStager {
    #[must_use]
    pub fn new(host: &str) -> Self {
        Self {
            host: host.to_owned(),
        }
    }
}

impl FileStager for SshFileStager {
    fn stage(&self, local_path: &Path) -> io::Result<StagedFile> {
        let (canonical, _) = validate_local_file(local_path)?;
        let file_name = canonical
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned());
        let ssh = stage_command(&self.host, &file_name);
        upload_via(Command::new(&ssh.program).args(&ssh.args), &canonical)
    }

    fn cleanup(&self, staged: &StagedFile) {
        let Some(dir) = staged.cleanup_dir.as_deref() else {
            return;
        };
        let Some(ssh) = cleanup_command(&self.host, dir) else {
            return;
        };
        run_cleanup(Command::new(&ssh.program).args(&ssh.args), CLEANUP_GRACE);
    }
}

/// Validates that `path` is an existing, readable, regular, non-empty file within
/// [`MAX_UPLOAD_BYTES`], returning its canonical path and length.
///
/// # Errors
/// Fails when the file is missing, not a regular file, empty, unreadable, or exceeds the size cap.
pub fn validate_local_file(path: &Path) -> io::Result<(PathBuf, u64)> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    let len = meta.len();
    if len == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "file is empty"));
    }
    if len > MAX_UPLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file exceeds 100 MiB upload limit",
        ));
    }
    // Opening verifies read permissions before any upload work begins.
    let _ = File::open(path)?;
    let canonical = fs::canonicalize(path)?;
    Ok((canonical, len))
}

/// Builds the `ssh` command line that streams stdin into a private temp dir on `host`.
#[must_use]
pub fn ssh_stage_argv(host: &str, file_name: &str) -> Vec<String> {
    let ssh = stage_command(host, file_name);
    iter::once(ssh.program).chain(ssh.args).collect()
}

/// Builds the `ssh` command line that removes a staged temporary directory on `host`, returning
/// `None` if `dir` does not carry the `tapback-send.` temp directory marker.
#[must_use]
pub fn ssh_cleanup_argv(host: &str, dir: &str) -> Option<Vec<String>> {
    let ssh = cleanup_command(host, dir)?;
    Some(iter::once(ssh.program).chain(ssh.args).collect())
}

fn stage_command(host: &str, file_name: &str) -> CommandSpawner {
    let safe_name = sanitized_stage_name(file_name);
    let remote = format!(
        "sh -c {} sh {}",
        sh_quote(STAGE_SCRIPT),
        sh_quote(&safe_name)
    );
    ssh_command(host, &remote)
}

fn sanitized_stage_name(file_name: &str) -> String {
    let cleaned: String = file_name.chars().filter(|c| !c.is_control()).collect();
    fitted(&plain_name(&cleaned, "attachment"))
}

fn cleanup_command(host: &str, dir: &str) -> Option<CommandSpawner> {
    if !is_valid_cleanup_dir(dir) {
        return None;
    }
    let remote = format!("sh -c {} sh {}", sh_quote(CLEANUP_SCRIPT), sh_quote(dir));
    Some(ssh_command(host, &remote))
}

/// Returns `true` only for absolute normalized paths whose final component starts with
/// `tapback-send.` followed by at least one character, preventing accidental removal of any
/// unrelated directory.
fn is_valid_cleanup_dir(dir: &str) -> bool {
    if dir.is_empty()
        || !dir.starts_with('/')
        || dir.ends_with('/')
        || dir.bytes().any(|b| matches!(b, b'\0' | b'\n' | b'\r'))
        || dir
            .split('/')
            .any(|segment| segment == "." || segment == "..")
    {
        return false;
    }
    dir.rsplit_once('/')
        .and_then(|(_, name)| name.strip_prefix(TEMP_DIR_PREFIX))
        .is_some_and(|suffix| !suffix.is_empty())
}

fn upload_via(command: &mut Command, local_path: &Path) -> io::Result<StagedFile> {
    upload_via_with_timeouts(
        command,
        local_path,
        MAX_UPLOAD_BYTES,
        UPLOAD_EXIT_GRACE,
        PIPE_GRACE,
    )
}

fn upload_via_with_timeouts(
    command: &mut Command,
    local_path: &Path,
    max_bytes: u64,
    exit_grace: Duration,
    pipe_grace: Duration,
) -> io::Result<StagedFile> {
    let file = File::open(local_path)?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(io::Error::other("child pipes missing"));
    };

    let (out_tx, out_rx) = mpsc::channel();
    let out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_STDOUT_BYTES as u64).read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });

    let (err_tx, err_rx) = mpsc::channel();
    let err_reader = thread::spawn(move || {
        let line = last_line(stderr);
        let _ = err_tx.send(line);
    });

    let mut limited = file.take(max_bytes.saturating_add(1));
    let write_res = io::copy(&mut limited, &mut stdin);
    // Closing stdin signals EOF to the remote `cat`.
    drop(stdin);

    let status = wait_bounded(&mut child, exit_grace)?;
    let detail = recv_bounded(&err_rx, err_reader, pipe_grace).flatten();
    let stdout_bytes = recv_bounded(&out_rx, out_reader, pipe_grace).unwrap_or_default();

    check_exit(status, detail)?;
    // After exit 0, any write error (including BrokenPipe from an early-closing remote child)
    // indicates a truncated upload and must fail rather than return Ok.
    let copied = write_res?;
    if copied > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file exceeds 100 MiB upload limit",
        ));
    }

    let stdout_str = String::from_utf8(stdout_bytes)
        .map_err(|_| io::Error::other("remote upload returned non-UTF-8 path"))?;
    let remote_path = stdout_str.trim_end_matches(['\r', '\n']).to_owned();
    if remote_path.is_empty() || remote_path.contains(['\n', '\r', '\0']) {
        return Err(io::Error::other("remote upload returned invalid path"));
    }
    let cleanup_dir = remote_path
        .rsplit_once('/')
        .filter(|(_, file)| !file.is_empty())
        .map(|(parent, _)| parent)
        .filter(|dir| is_valid_cleanup_dir(dir))
        .map(str::to_owned);
    Ok(StagedFile {
        remote_path,
        cleanup_dir,
    })
}

fn recv_bounded<T>(
    rx: &mpsc::Receiver<T>,
    handle: thread::JoinHandle<()>,
    grace: Duration,
) -> Option<T> {
    match rx.recv_timeout(grace) {
        Ok(val) => {
            let _ = handle.join();
            Some(val)
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            None
        }
        Err(RecvTimeoutError::Timeout) => None,
    }
}

fn run_cleanup(command: &mut Command, grace: Duration) {
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let _ = wait_bounded(&mut child, grace);
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use super::*;

    #[test]
    fn local_stager_canonicalizes_regular_file_and_cleanup_keeps_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo.png");
        fs::write(&file, b"synthetic png").unwrap();

        let stager = LocalFileStager;
        let result = stager.stage(&file).unwrap();
        let canonical = fs::canonicalize(&file).unwrap();
        assert_eq!(result.remote_path, canonical.to_str().unwrap());
        assert_eq!(result.cleanup_dir, None);

        stager.cleanup(&result);
        assert!(file.is_file());
        assert_eq!(fs::read(&file).unwrap(), b"synthetic png");
    }

    #[test]
    fn validate_local_file_rejects_missing_directory_empty_and_oversized() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("missing.png");
        let err = validate_local_file(&missing).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let err = validate_local_file(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("regular file"), "{err}");

        let empty = dir.path().join("empty.png");
        fs::write(&empty, b"").unwrap();
        let err = validate_local_file(&empty).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("empty"), "{err}");

        let oversized = dir.path().join("huge.bin");
        let f = File::create(&oversized).unwrap();
        f.set_len(MAX_UPLOAD_BYTES + 1).unwrap();
        let err = validate_local_file(&oversized).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("100 MiB"), "{err}");
    }

    #[test]
    fn ssh_stage_argv_quotes_sanitized_filename_and_uses_safe_mktemp() {
        let argv = ssh_stage_argv("mac", "../it's a photo.png");
        assert_eq!(argv.first().map(String::as_str), Some("ssh"));
        assert!(argv.iter().any(|a| a == "BatchMode=yes"), "{argv:?}");
        let remote = argv.last().unwrap();
        assert!(remote.contains("umask 077"), "{remote}");
        assert!(remote.contains("mktemp -d"), "{remote}");
        assert!(remote.contains("${dir:?}"), "{remote}");
        assert!(remote.contains("tapback-send.XXXXXX"), "{remote}");
        // Path separators and leading dots stripped, single quote safely shell-quoted.
        assert!(remote.contains(r"'it'\''s a photo.png'"), "{remote}");
        assert!(!remote.contains("../"), "{remote}");
    }

    #[test]
    fn ssh_cleanup_argv_rejects_paths_without_tapback_send_marker() {
        let ok = ssh_cleanup_argv("mac", "/tmp/tapback-send.AbC123").unwrap();
        assert_eq!(ok.first().map(String::as_str), Some("ssh"));
        assert!(ok.iter().any(|a| a == "BatchMode=yes"), "{ok:?}");
        let remote = ok.last().unwrap();
        assert!(remote.contains("${1:?}"), "{remote}");
        assert!(remote.contains("'/tmp/tapback-send.AbC123'"), "{remote}");

        for bad in [
            "/tmp",
            "/",
            "",
            "/tmp/other",
            "/tmp/tapback-send.abc/..",
            "/tmp/tapback-send.",
            "tapback-send.abc",
            "/tmp/tapback-send.abc/sub",
            "/tmp/tapback-send.abc/",
            "/tmp/tapback-send.abc\n",
            "/tmp/./tapback-send.abc",
            r"/tmp\tapback-send.abc",
        ] {
            assert_eq!(ssh_cleanup_argv("mac", bad), None, "should reject {bad:?}");
        }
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

    #[cfg(unix)]
    #[test]
    fn upload_via_and_cleanup_run_posix_scripts_end_to_end() {
        let src_dir = tempfile::tempdir().unwrap();
        let remote_tmp = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("it's a photo.png");
        fs::write(&src, b"synthetic payload bytes").unwrap();

        let mut upload_cmd = Command::new("sh");
        upload_cmd.env("TMPDIR", remote_tmp.path()).args([
            "-c",
            STAGE_SCRIPT,
            "sh",
            "it's a photo.png",
        ]);
        let staged = upload_via(&mut upload_cmd, &src).unwrap();
        assert_eq!(
            fs::read(&staged.remote_path).unwrap(),
            b"synthetic payload bytes"
        );
        let cleanup_dir = staged.cleanup_dir.as_deref().unwrap();
        assert!(Path::new(cleanup_dir).is_dir());

        let mut cleanup_cmd = Command::new("sh");
        cleanup_cmd.args(["-c", CLEANUP_SCRIPT, "sh", cleanup_dir]);
        run_cleanup(&mut cleanup_cmd, Duration::from_secs(2));
        assert!(!Path::new(cleanup_dir).exists());
    }

    #[cfg(unix)]
    #[test]
    fn stage_script_preserves_trailing_space_end_to_end() {
        let src_dir = tempfile::tempdir().unwrap();
        let remote_tmp = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("photo.png");
        fs::write(&src, b"synthetic bytes").unwrap();

        let safe = sanitized_stage_name("line1\nphoto .png ");
        assert_eq!(safe, "line1photo .png ");
        let mut upload_cmd = Command::new("sh");
        upload_cmd
            .env("TMPDIR", remote_tmp.path())
            .args(["-c", STAGE_SCRIPT, "sh", &safe]);
        let uploaded = upload_via(&mut upload_cmd, &src).unwrap();
        assert!(uploaded.remote_path.ends_with("/line1photo .png "));
        assert_eq!(fs::read(&uploaded.remote_path).unwrap(), b"synthetic bytes");
    }

    #[test]
    fn upload_via_reports_stderr_on_failure_and_empty_stdout() {
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("photo.png");
        fs::write(&src, b"synthetic").unwrap();

        #[cfg(unix)]
        let mut fail_cmd = shell_cmd("echo 'synthetic: disk full' >&2; exit 1");
        #[cfg(windows)]
        let mut fail_cmd = shell_cmd("[Console]::Error.WriteLine('synthetic: disk full'); exit 1");
        let err = upload_via(&mut fail_cmd, &src).unwrap_err();
        assert_eq!(err.to_string(), "synthetic: disk full (exit 1)");

        #[cfg(unix)]
        let mut empty_cmd = shell_cmd("cat >/dev/null");
        #[cfg(windows)]
        let mut empty_cmd = shell_cmd("[Console]::OpenStandardInput().CopyTo([IO.Stream]::Null)");
        let err = upload_via(&mut empty_cmd, &src).unwrap_err();
        assert!(err.to_string().contains("invalid path"), "{err}");
    }

    #[test]
    fn upload_via_strips_control_chars_preserves_trailing_space_and_rejects_early_close_or_growth()
    {
        let argv = ssh_stage_argv("mac", "line1\nline2 .png ");
        let remote = argv.last().unwrap();
        assert!(remote.contains("'line1line2 .png '"), "{remote}");
        assert!(!remote.contains("line1\nline2"), "{remote}");

        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("photo.png");
        fs::write(&src, b"synthetic bytes").unwrap();

        // Trailing space in sanitized filename is preserved intact.
        let safe = sanitized_stage_name("line1\nphoto .png ");
        assert_eq!(safe, "line1photo .png ");
        assert_eq!(sanitized_stage_name("..."), "attachment");

        // Early-closing remote child returning exit 0 triggers BrokenPipe and must fail.
        let big = src_dir.path().join("big.bin");
        fs::write(&big, vec![b'z'; 512 * 1024]).unwrap();
        #[cfg(unix)]
        let mut early_exit = shell_cmd(r"printf '/tmp/tapback-send.early/big.bin\n'; exit 0");
        #[cfg(windows)]
        let mut early_exit = shell_cmd(
            "[Console]::Write('/tmp/tapback-send.early/big.bin' + [char]10); [Console]::Out.Flush(); exit 0",
        );
        let err = upload_via(&mut early_exit, &big).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);

        // TOCTOU file growth past the cap fails even if the child exits 0.
        #[cfg(unix)]
        let mut capped_cmd = shell_cmd(r"cat >/dev/null; printf '/tmp/tapback-send.cap/f\n'");
        #[cfg(windows)]
        let mut capped_cmd = shell_cmd(
            "[Console]::OpenStandardInput().CopyTo([IO.Stream]::Null); [Console]::Write('/tmp/tapback-send.cap/f' + [char]10); [Console]::Out.Flush()",
        );
        let err = upload_via_with_timeouts(&mut capped_cmd, &src, 4, UPLOAD_EXIT_GRACE, PIPE_GRACE)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("100 MiB"), "{err}");
    }

    #[test]
    fn ssh_stager_cleanup_ignores_missing_or_invalid_cleanup_dir() {
        let stager = SshFileStager::new("synthetic-host.example.com");
        // Neither call spawns ssh because cleanup_dir is None or lacks the marker.
        stager.cleanup(&StagedFile {
            remote_path: "/tmp/anything".to_owned(),
            cleanup_dir: None,
        });
        stager.cleanup(&StagedFile {
            remote_path: "/tmp/other/file.png".to_owned(),
            cleanup_dir: Some("/tmp/other".to_owned()),
        });
    }

    #[test]
    fn upload_via_splits_remote_posix_paths_without_host_separators() {
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("photo.png");
        fs::write(&src, b"synthetic").unwrap();

        #[cfg(unix)]
        let mut bs_cmd = shell_cmd(r"cat >/dev/null; printf '/tmp/tapback-send.bs/a\\b.png\n'");
        #[cfg(windows)]
        let mut bs_cmd = shell_cmd(
            r"[Console]::OpenStandardInput().CopyTo([IO.Stream]::Null); [Console]::Write('/tmp/tapback-send.bs/a\b.png' + [char]10); [Console]::Out.Flush()",
        );
        let staged = upload_via(&mut bs_cmd, &src).unwrap();
        assert_eq!(staged.cleanup_dir.as_deref(), Some("/tmp/tapback-send.bs"));

        #[cfg(unix)]
        let mut dir_cmd = shell_cmd(r"cat >/dev/null; printf '/tmp/tapback-send.dir/\n'");
        #[cfg(windows)]
        let mut dir_cmd = shell_cmd(
            "[Console]::OpenStandardInput().CopyTo([IO.Stream]::Null); [Console]::Write('/tmp/tapback-send.dir/' + [char]10); [Console]::Out.Flush()",
        );
        let trailing = upload_via(&mut dir_cmd, &src).unwrap();
        assert_eq!(trailing.cleanup_dir, None);
    }
}
