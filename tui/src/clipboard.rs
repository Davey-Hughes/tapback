//! System clipboard image capture and private cache persistence for pasted screenshots.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tapback_core::config::Platform;
use tapback_core::stage::MAX_UPLOAD_BYTES;

/// Bound on how long a clipboard helper may run before it is killed so a stalled clipboard owner
/// never wedges the background worker.
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);
/// PowerShell startup plus `System.Windows.Forms` load can take longer than native tools on cold
/// Windows hosts, so give the Windows helper a 5-second bound.
const WINDOWS_CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(15);
/// Bound on buffered clipboard helper stderr so noisy failures cannot exhaust memory.
const STDERR_TAIL: usize = 4096;

/// PowerShell snippet that captures a clipboard image in STA mode and writes PNG bytes to
/// `$env:TAPBACK_CLIPBOARD_OUT`, exiting `2` when the clipboard has no image.
const WINDOWS_CLIPBOARD_SCRIPT: &str = concat!(
    "Add-Type -AssemblyName System.Windows.Forms\n",
    "Add-Type -AssemblyName System.Drawing\n",
    "$img = [System.Windows.Forms.Clipboard]::GetImage()\n",
    "if ($null -eq $img) { exit 2 }\n",
    "try {\n",
    "    $img.Save($env:TAPBACK_CLIPBOARD_OUT, [System.Drawing.Imaging.ImageFormat]::Png)\n",
    "} finally {\n",
    "    $img.Dispose()\n",
    "}",
);

static CLIPBOARD_SEQ: AtomicU64 = AtomicU64::new(0);

/// Raw image bytes captured from the system clipboard along with their file extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    pub bytes: Vec<u8>,
    pub ext: &'static str,
}

/// Why reading an image from the system clipboard failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardError {
    Empty,
    MissingTool(&'static str),
    TooLarge,
    Timeout,
    Failed(String),
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("clipboard has no image"),
            Self::MissingTool(tool) => write!(f, "install {tool} to paste clipboard images"),
            Self::TooLarge => f.write_str("clipboard image exceeds 100 MiB limit"),
            Self::Timeout => f.write_str("clipboard read timed out"),
            Self::Failed(reason) => write!(f, "clipboard read failed: {reason}"),
        }
    }
}

/// Reads an image from the system clipboard.
pub trait ClipboardReader: Send + Sync {
    /// Captures a PNG or JPEG image from the clipboard.
    ///
    /// # Errors
    /// Fails when no image is on the clipboard, the platform tool is missing, or the read times
    /// out or exceeds the size cap.
    fn read_image(&self) -> Result<ClipboardImage, ClipboardError>;
}

/// Platform clipboard image reader (`wl-paste`, `xclip`, macOS `pngpaste`/`osascript`, or Windows
/// PowerShell).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboardReader;

impl ClipboardReader for SystemClipboardReader {
    fn read_image(&self) -> Result<ClipboardImage, ClipboardError> {
        let wayland = env::var("WAYLAND_DISPLAY").ok();
        let x11 = env::var("DISPLAY").ok();
        match select_backend(Platform::current(), wayland.as_deref(), x11.as_deref()) {
            ClipboardBackend::Wayland => read_wayland(),
            ClipboardBackend::X11 => read_x11(),
            ClipboardBackend::MacOs => read_macos(),
            ClipboardBackend::Windows => read_windows(),
            ClipboardBackend::Unsupported => Err(ClipboardError::Failed(
                "no display server detected".to_owned(),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardBackend {
    Wayland,
    X11,
    MacOs,
    Windows,
    Unsupported,
}

pub(crate) fn select_backend(
    platform: Platform,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> ClipboardBackend {
    match platform {
        Platform::MacOs => ClipboardBackend::MacOs,
        Platform::Windows => ClipboardBackend::Windows,
        Platform::Other => {
            if wayland_display.is_some_and(|v| !v.is_empty()) {
                ClipboardBackend::Wayland
            } else if x11_display.is_some_and(|v| !v.is_empty()) {
                ClipboardBackend::X11
            } else {
                ClipboardBackend::Unsupported
            }
        }
    }
}

fn read_wayland() -> Result<ClipboardImage, ClipboardError> {
    let mut png = Command::new("wl-paste");
    png.args(["--no-newline", "--type", "image/png"]);
    match run_clipboard_cmd(&mut png, "wl-paste", CLIPBOARD_TIMEOUT, MAX_UPLOAD_BYTES) {
        Ok(bytes) => Ok(ClipboardImage { bytes, ext: "png" }),
        Err(ClipboardError::Empty) => {
            let mut jpg = Command::new("wl-paste");
            jpg.args(["--no-newline", "--type", "image/jpeg"]);
            let bytes =
                run_clipboard_cmd(&mut jpg, "wl-paste", CLIPBOARD_TIMEOUT, MAX_UPLOAD_BYTES)?;
            Ok(ClipboardImage { bytes, ext: "jpg" })
        }
        Err(err) => Err(err),
    }
}

fn read_x11() -> Result<ClipboardImage, ClipboardError> {
    let mut png = Command::new("xclip");
    png.args(["-selection", "clipboard", "-t", "image/png", "-o"]);
    match run_clipboard_cmd(&mut png, "xclip", CLIPBOARD_TIMEOUT, MAX_UPLOAD_BYTES) {
        Ok(bytes) => Ok(ClipboardImage { bytes, ext: "png" }),
        Err(ClipboardError::Empty) => {
            let mut jpg = Command::new("xclip");
            jpg.args(["-selection", "clipboard", "-t", "image/jpeg", "-o"]);
            let bytes = run_clipboard_cmd(&mut jpg, "xclip", CLIPBOARD_TIMEOUT, MAX_UPLOAD_BYTES)?;
            Ok(ClipboardImage { bytes, ext: "jpg" })
        }
        Err(err) => Err(err),
    }
}

fn read_macos() -> Result<ClipboardImage, ClipboardError> {
    let mut pngpaste = Command::new("pngpaste");
    pngpaste.arg("-");
    match run_clipboard_cmd(
        &mut pngpaste,
        "pngpaste",
        CLIPBOARD_TIMEOUT,
        MAX_UPLOAD_BYTES,
    ) {
        Ok(bytes) => Ok(ClipboardImage { bytes, ext: "png" }),
        Err(ClipboardError::MissingTool(_)) => read_macos_osascript(),
        Err(err) => Err(err),
    }
}

struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn windows_clipboard_spec(
    out_path: &Path,
) -> (&'static str, Vec<&'static str>, (&'static str, OsString)) {
    (
        "powershell.exe",
        vec![
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-Command",
            WINDOWS_CLIPBOARD_SCRIPT,
        ],
        ("TAPBACK_CLIPBOARD_OUT", out_path.as_os_str().to_os_string()),
    )
}

fn read_png_temp_file(
    tool: &'static str,
    timeout: Duration,
    empty_exit: Option<i32>,
    build_cmd: impl FnOnce(&Path) -> Command,
) -> Result<ClipboardImage, ClipboardError> {
    let dir = create_exclusive_temp_dir(&env::temp_dir())
        .map_err(|e| ClipboardError::Failed(e.to_string()))?;
    let _cleanup = RemoveDirOnDrop(dir.clone());
    let out_path = dir.join("clip.png");
    let mut cmd = build_cmd(&out_path);
    run_clipboard_status(&mut cmd, tool, timeout, empty_exit)?;
    let meta = fs::metadata(&out_path).map_err(|_| ClipboardError::Empty)?;
    if meta.len() == 0 {
        return Err(ClipboardError::Empty);
    }
    if meta.len() > MAX_UPLOAD_BYTES {
        return Err(ClipboardError::TooLarge);
    }
    let bytes = fs::read(&out_path).map_err(|e| ClipboardError::Failed(e.to_string()))?;
    Ok(ClipboardImage { bytes, ext: "png" })
}

fn read_macos_osascript() -> Result<ClipboardImage, ClipboardError> {
    read_png_temp_file("osascript", CLIPBOARD_TIMEOUT, None, |out_path| {
        let script = concat!(
            "on run argv\n",
            "set targetPath to POSIX file (item 1 of argv)\n",
            "set imgData to the clipboard as «class PNGf»\n",
            "set fh to open for access targetPath with write permission\n",
            "set eof fh to 0\n",
            "write imgData to fh\n",
            "close access fh\n",
            "end run\n",
        );
        let mut cmd = Command::new("osascript");
        cmd.args(["-e", script, "--"]).arg(out_path);
        cmd
    })
}

fn read_windows() -> Result<ClipboardImage, ClipboardError> {
    read_png_temp_file(
        "powershell.exe",
        WINDOWS_CLIPBOARD_TIMEOUT,
        Some(2),
        |out_path| {
            let (program, args, (env_key, env_val)) = windows_clipboard_spec(out_path);
            let mut cmd = Command::new(program);
            cmd.args(args).env(env_key, env_val);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd
        },
    )
}

fn spawn_clipboard_child(
    cmd: &mut Command,
    tool: &'static str,
) -> Result<process::Child, ClipboardError> {
    cmd.spawn().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            ClipboardError::MissingTool(tool)
        } else {
            ClipboardError::Failed(e.to_string())
        }
    })
}

fn wait_for_child(
    child: &mut process::Child,
    timeout: Duration,
) -> Result<process::ExitStatus, ClipboardError> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ClipboardError::Timeout);
                }
                thread::sleep(
                    POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ClipboardError::Failed(e.to_string()));
            }
        }
    }
}

fn last_stderr_line(mut stderr: impl Read) -> Option<String> {
    let mut tail = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > STDERR_TAIL {
                    tail.drain(..tail.len() - STDERR_TAIL);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&tail)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(str::to_owned)
}

fn run_clipboard_status(
    cmd: &mut Command,
    tool: &'static str,
    timeout: Duration,
    empty_exit: Option<i32>,
) -> Result<(), ClipboardError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if empty_exit.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = spawn_clipboard_child(cmd, tool)?;
    let stderr_reader = if empty_exit.is_some() {
        child.stderr.take().map(|stderr| {
            let (tx, rx) = mpsc::channel();
            let handle = thread::spawn(move || {
                let _ = tx.send(last_stderr_line(stderr));
            });
            (rx, handle)
        })
    } else {
        None
    };
    let status = wait_for_child(&mut child, timeout)?;
    if status.success() {
        return Ok(());
    }
    if empty_exit.is_none() || status.code() == empty_exit {
        return Err(ClipboardError::Empty);
    }
    let detail =
        stderr_reader.and_then(
            |(rx, handle)| match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(line) => {
                    let _ = handle.join();
                    line
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                    None
                }
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            },
        );
    let exit = status.code().map_or_else(
        || "killed by a signal".to_owned(),
        |code| format!("exit {code}"),
    );
    let reason = match detail {
        Some(line) => format!("{line} ({exit})"),
        None => exit,
    };
    Err(ClipboardError::Failed(reason))
}

fn run_clipboard_cmd(
    cmd: &mut Command,
    tool: &'static str,
    timeout: Duration,
    max_bytes: u64,
) -> Result<Vec<u8>, ClipboardError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = spawn_clipboard_child(cmd, tool)?;
    let Some(stdout) = child.stdout.take() else {
        return Err(ClipboardError::Failed("child stdout missing".to_owned()));
    };
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let res = stdout
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf);
        let _ = tx.send(res.map(|_| buf));
    });

    let status = wait_for_child(&mut child, timeout)?;

    let bytes = match rx.recv_timeout(Duration::from_millis(250)) {
        Ok(Ok(bytes)) => {
            let _ = reader.join();
            bytes
        }
        Ok(Err(e)) => {
            let _ = reader.join();
            return Err(ClipboardError::Failed(e.to_string()));
        }
        Err(_) => return Err(ClipboardError::Timeout),
    };

    if bytes.len() as u64 > max_bytes {
        return Err(ClipboardError::TooLarge);
    }
    if !status.success() || bytes.is_empty() {
        return Err(ClipboardError::Empty);
    }
    Ok(bytes)
}

/// Saves `image` into `<cache_dir>/clipboard/clipboard-<unix_secs>-<seq>.<ext>` with private
/// permissions via an atomic rename.
///
/// # Errors
/// Fails when the cache directory cannot be created or written.
pub fn save_clipboard_image(cache_dir: &Path, image: &ClipboardImage) -> io::Result<PathBuf> {
    let dir = cache_dir.join("clipboard");
    create_private_dir(&dir)?;

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let seq = CLIPBOARD_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("clipboard-{secs}-{seq}.{}", image.ext);
    let dest = dir.join(&name);
    let part = dir.join(format!(".{name}.{}.part", process::id()));

    let written = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&part)?;
        file.write_all(&image.bytes)?;
        file.sync_all()?;
        // Release the handle before rename: Windows refuses to rename an open file.
        drop(file);
        fs::rename(&part, &dest)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&part);
    }
    written.map(|()| dest)
}

fn private_dir_builder() -> fs::DirBuilder {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    }
    #[cfg(not(unix))]
    {
        fs::DirBuilder::new()
    }
}

fn create_exclusive_temp_dir(base: &Path) -> io::Result<PathBuf> {
    const MAX_ATTEMPTS: usize = 64;
    for _ in 0..MAX_ATTEMPTS {
        let seq = CLIPBOARD_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("tapback-clip.{}.{seq}", process::id()));
        match private_dir_builder().create(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create temporary directory",
    ))
}

fn create_private_dir(folder: &Path) -> io::Result<()> {
    private_dir_builder().recursive(true).create(folder)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn save_clipboard_image_writes_private_file_in_clipboard_cache() {
        let dir = tempfile::tempdir().unwrap();
        let image = ClipboardImage {
            bytes: b"\x89PNG\r\n\x1a\nsynthetic".to_vec(),
            ext: "png",
        };
        let saved = save_clipboard_image(dir.path(), &image).unwrap();
        assert_eq!(saved.parent(), Some(dir.path().join("clipboard").as_path()));
        assert_eq!(saved.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(fs::read(&saved).unwrap(), image.bytes);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&saved).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(saved.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
    }

    #[test]
    fn clipboard_backend_selection_matches_env() {
        use tapback_core::config::Platform;

        assert_eq!(
            select_backend(Platform::MacOs, Some("wayland-0"), Some(":0")),
            ClipboardBackend::MacOs
        );
        assert_eq!(
            select_backend(Platform::Windows, Some("wayland-0"), Some(":0")),
            ClipboardBackend::Windows
        );
        assert_eq!(
            select_backend(Platform::Windows, None, None),
            ClipboardBackend::Windows
        );
        assert_eq!(
            select_backend(Platform::Other, Some("wayland-0"), Some(":0")),
            ClipboardBackend::Wayland
        );
        assert_eq!(
            select_backend(Platform::Other, Some(""), Some(":0")),
            ClipboardBackend::X11
        );
        assert_eq!(
            select_backend(Platform::Other, None, Some(":0")),
            ClipboardBackend::X11
        );
        assert_eq!(
            select_backend(Platform::Other, None, None),
            ClipboardBackend::Unsupported
        );
    }

    #[test]
    fn windows_clipboard_spec_uses_sta_powershell_and_env_var() {
        let out_path = PathBuf::from(r"C:\Users\me\AppData\Local\Temp\tapback-clip\clip.png");
        let (program, args, (env_key, env_val)) = windows_clipboard_spec(&out_path);
        assert_eq!(program, "powershell.exe");
        assert_eq!(
            args,
            vec![
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-WindowStyle",
                "Hidden",
                "-Command",
                WINDOWS_CLIPBOARD_SCRIPT,
            ]
        );
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("System.Windows.Forms"));
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("System.Drawing"));
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("GetImage()"));
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("$env:TAPBACK_CLIPBOARD_OUT"));
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("exit 2"));
        assert!(WINDOWS_CLIPBOARD_SCRIPT.contains("Dispose()"));
        assert_eq!(env_key, "TAPBACK_CLIPBOARD_OUT");
        assert_eq!(env_val, out_path.as_os_str());
    }

    #[cfg(unix)]
    const TEST_SHELL: &str = "sh";
    #[cfg(windows)]
    const TEST_SHELL: &str = "powershell.exe";

    #[cfg(unix)]
    fn shell_cmd(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[cfg(windows)]
    fn shell_cmd(script: &str) -> Command {
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        cmd
    }

    fn nonexistent_tool_path() -> &'static str {
        #[cfg(windows)]
        {
            r"C:\nonexistent\synthetic-clip-tool"
        }
        #[cfg(not(windows))]
        {
            "/nonexistent/synthetic-clip-tool"
        }
    }

    #[test]
    fn png_temp_file_handles_success_empty_zero_byte_and_missing_tool() {
        let ok = read_png_temp_file(TEST_SHELL, Duration::from_secs(10), Some(2), |out_path| {
            #[cfg(unix)]
            {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", r#"printf 'PNGDATA' > "$1""#, "--"])
                    .arg(out_path);
                cmd
            }
            #[cfg(windows)]
            {
                let mut cmd = shell_cmd(
                    "[IO.File]::WriteAllBytes($env:TAPBACK_TEST_OUT, [Text.Encoding]::ASCII.GetBytes('PNGDATA'))",
                );
                cmd.env("TAPBACK_TEST_OUT", out_path);
                cmd
            }
        })
        .unwrap();
        assert_eq!(
            ok,
            ClipboardImage {
                bytes: b"PNGDATA".to_vec(),
                ext: "png",
            }
        );

        let zero_byte =
            read_png_temp_file(TEST_SHELL, Duration::from_secs(10), Some(2), |out_path| {
                #[cfg(unix)]
                {
                    let mut cmd = Command::new("sh");
                    cmd.args(["-c", r#": > "$1""#, "--"]).arg(out_path);
                    cmd
                }
                #[cfg(windows)]
                {
                    let mut cmd = shell_cmd("[IO.File]::Create($env:TAPBACK_TEST_OUT).Dispose()");
                    cmd.env("TAPBACK_TEST_OUT", out_path);
                    cmd
                }
            });
        assert_eq!(zero_byte, Err(ClipboardError::Empty));

        let missing_output =
            read_png_temp_file(TEST_SHELL, Duration::from_secs(10), Some(2), |_| {
                shell_cmd("exit 0")
            });
        assert_eq!(missing_output, Err(ClipboardError::Empty));

        let missing_tool =
            read_png_temp_file("clip-tool", Duration::from_secs(10), Some(2), |_| {
                Command::new(nonexistent_tool_path())
            });
        assert_eq!(missing_tool, Err(ClipboardError::MissingTool("clip-tool")));
    }

    #[test]
    fn clipboard_status_distinguishes_empty_exit_from_failure() {
        let mut empty_exit = shell_cmd("exit 2");
        assert_eq!(
            run_clipboard_status(
                &mut empty_exit,
                TEST_SHELL,
                Duration::from_secs(10),
                Some(2)
            ),
            Err(ClipboardError::Empty)
        );

        #[cfg(unix)]
        let mut err_with_stderr =
            shell_cmd("echo 'first line' >&2; echo 'clipboard error' >&2; exit 1");
        #[cfg(windows)]
        let mut err_with_stderr = shell_cmd(
            "[Console]::Error.WriteLine('first line'); [Console]::Error.WriteLine('clipboard error'); exit 1",
        );
        assert_eq!(
            run_clipboard_status(
                &mut err_with_stderr,
                TEST_SHELL,
                Duration::from_secs(10),
                Some(2)
            ),
            Err(ClipboardError::Failed(
                "clipboard error (exit 1)".to_owned()
            ))
        );

        let mut err_no_stderr = shell_cmd("exit 1");
        assert_eq!(
            run_clipboard_status(
                &mut err_no_stderr,
                TEST_SHELL,
                Duration::from_secs(10),
                Some(2)
            ),
            Err(ClipboardError::Failed("exit 1".to_owned()))
        );

        #[cfg(unix)]
        let mut osascript_empty = shell_cmd("echo 'no png data' >&2; exit 1");
        #[cfg(windows)]
        let mut osascript_empty = shell_cmd("[Console]::Error.WriteLine('no png data'); exit 1");
        assert_eq!(
            run_clipboard_status(
                &mut osascript_empty,
                TEST_SHELL,
                Duration::from_secs(10),
                None
            ),
            Err(ClipboardError::Empty)
        );

        #[cfg(unix)]
        let mut slow_status = shell_cmd("sleep 5");
        #[cfg(windows)]
        let mut slow_status = shell_cmd("Start-Sleep -Seconds 5");
        assert_eq!(
            run_clipboard_status(
                &mut slow_status,
                TEST_SHELL,
                Duration::from_millis(60),
                Some(2)
            ),
            Err(ClipboardError::Timeout)
        );

        let noisy = format!("{}\nfinal line\n\n", "x".repeat(STDERR_TAIL + 256));
        assert_eq!(
            last_stderr_line(noisy.as_bytes()),
            Some("final line".to_owned())
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_clipboard_script_parses_cleanly_in_powershell() {
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$errs = $null; [void][System.Management.Automation.Language.Parser]::ParseInput($env:TAPBACK_SCRIPT, [ref]$null, [ref]$errs); if ($errs.Count -gt 0) { $errs | ForEach-Object { [Console]::Error.WriteLine($_.ToString()) }; exit 1 }",
            ])
            .env("TAPBACK_SCRIPT", WINDOWS_CLIPBOARD_SCRIPT)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "PowerShell AST parse failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn clipboard_cmd_handles_success_empty_too_large_missing_and_timeout() {
        #[cfg(unix)]
        let mut ok_cmd = shell_cmd("printf 'PNGDATA'");
        #[cfg(windows)]
        let mut ok_cmd = shell_cmd("[Console]::Write('PNGDATA')");
        let bytes =
            run_clipboard_cmd(&mut ok_cmd, TEST_SHELL, Duration::from_secs(10), 1024).unwrap();
        assert_eq!(bytes, b"PNGDATA");

        let mut empty_cmd = shell_cmd("exit 1");
        assert_eq!(
            run_clipboard_cmd(&mut empty_cmd, TEST_SHELL, Duration::from_secs(10), 1024),
            Err(ClipboardError::Empty)
        );

        #[cfg(unix)]
        let mut big_cmd = shell_cmd("printf '1234567890'");
        #[cfg(windows)]
        let mut big_cmd = shell_cmd("[Console]::Write('1234567890')");
        assert_eq!(
            run_clipboard_cmd(&mut big_cmd, TEST_SHELL, Duration::from_secs(10), 5),
            Err(ClipboardError::TooLarge)
        );

        let mut missing_cmd = Command::new(nonexistent_tool_path());
        assert_eq!(
            run_clipboard_cmd(&mut missing_cmd, "clip-tool", Duration::from_secs(10), 1024),
            Err(ClipboardError::MissingTool("clip-tool"))
        );

        #[cfg(unix)]
        let mut slow_cmd = shell_cmd("sleep 5");
        #[cfg(windows)]
        let mut slow_cmd = shell_cmd("Start-Sleep -Seconds 5");
        assert_eq!(
            run_clipboard_cmd(&mut slow_cmd, TEST_SHELL, Duration::from_millis(60), 1024),
            Err(ClipboardError::Timeout)
        );

        assert!(ClipboardError::Empty.to_string().contains("no image"));
        assert!(
            ClipboardError::MissingTool("wl-paste")
                .to_string()
                .contains("wl-paste")
        );
        assert!(ClipboardError::TooLarge.to_string().contains("100 MiB"));
        assert!(ClipboardError::Timeout.to_string().contains("timed out"));
        assert!(
            ClipboardError::Failed("boom".to_owned())
                .to_string()
                .contains("boom")
        );
    }

    #[test]
    fn exclusive_temp_dir_skips_preexisting_directory_and_sets_private_mode() {
        let base = tempfile::tempdir().unwrap();
        let next_seq = CLIPBOARD_SEQ.load(Ordering::Relaxed);
        let colliding = base
            .path()
            .join(format!("tapback-clip.{}.{next_seq}", process::id()));
        fs::create_dir(&colliding).unwrap();
        let sentinel = colliding.join("keep.txt");
        fs::write(&sentinel, b"do not delete").unwrap();

        let created = create_exclusive_temp_dir(base.path()).unwrap();
        assert_ne!(created, colliding);
        assert!(created.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&created).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        {
            let _guard = RemoveDirOnDrop(created.clone());
        }
        assert!(!created.exists());
        assert!(sentinel.is_file());
        assert_eq!(fs::read(&sentinel).unwrap(), b"do not delete");
    }
}
