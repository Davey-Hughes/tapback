//! System clipboard image capture and private cache persistence for pasted screenshots.

use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tapback_core::stage::MAX_UPLOAD_BYTES;

/// Bound on how long a clipboard helper may run before it is killed so a stalled clipboard owner
/// never wedges the background worker.
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(15);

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

/// Platform clipboard image reader (`wl-paste`, `xclip`, or macOS `pngpaste`/`osascript`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboardReader;

impl ClipboardReader for SystemClipboardReader {
    fn read_image(&self) -> Result<ClipboardImage, ClipboardError> {
        let wayland = env::var("WAYLAND_DISPLAY").ok();
        let x11 = env::var("DISPLAY").ok();
        match select_backend(
            cfg!(target_os = "macos"),
            wayland.as_deref(),
            x11.as_deref(),
        ) {
            ClipboardBackend::Wayland => read_wayland(),
            ClipboardBackend::X11 => read_x11(),
            ClipboardBackend::MacOs => read_macos(),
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
    Unsupported,
}

pub(crate) fn select_backend(
    is_macos: bool,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> ClipboardBackend {
    if is_macos {
        ClipboardBackend::MacOs
    } else if wayland_display.is_some_and(|v| !v.is_empty()) {
        ClipboardBackend::Wayland
    } else if x11_display.is_some_and(|v| !v.is_empty()) {
        ClipboardBackend::X11
    } else {
        ClipboardBackend::Unsupported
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

fn read_macos_osascript() -> Result<ClipboardImage, ClipboardError> {
    let dir = create_exclusive_temp_dir(&env::temp_dir())
        .map_err(|e| ClipboardError::Failed(e.to_string()))?;
    let _cleanup = RemoveDirOnDrop(dir.clone());
    let out_path = dir.join("clip.png");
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
    cmd.args(["-e", script, "--"]).arg(&out_path);
    match run_clipboard_status(&mut cmd, "osascript", CLIPBOARD_TIMEOUT) {
        Ok(()) => {}
        Err(err) => return Err(err),
    }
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

fn run_clipboard_status(
    cmd: &mut Command,
    tool: &'static str,
    timeout: Duration,
) -> Result<(), ClipboardError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                ClipboardError::MissingTool(tool)
            } else {
                ClipboardError::Failed(e.to_string())
            }
        })?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(ClipboardError::Empty)
                };
            }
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
            Err(e) => return Err(ClipboardError::Failed(e.to_string())),
        }
    }
}

fn run_clipboard_cmd(
    cmd: &mut Command,
    tool: &'static str,
    timeout: Duration,
    max_bytes: u64,
) -> Result<Vec<u8>, ClipboardError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                ClipboardError::MissingTool(tool)
            } else {
                ClipboardError::Failed(e.to_string())
            }
        })?;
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

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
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
    };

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
        fs::rename(&part, &dest)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&part);
    }
    written.map(|()| dest)
}

fn create_exclusive_temp_dir(base: &Path) -> io::Result<PathBuf> {
    const MAX_ATTEMPTS: usize = 64;
    for _ in 0..MAX_ATTEMPTS {
        let seq = CLIPBOARD_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("tapback-clip.{}.{seq}", process::id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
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
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(folder)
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
        assert_eq!(
            select_backend(true, Some("wayland-0"), Some(":0")),
            ClipboardBackend::MacOs
        );
        assert_eq!(
            select_backend(false, Some("wayland-0"), Some(":0")),
            ClipboardBackend::Wayland
        );
        assert_eq!(
            select_backend(false, Some(""), Some(":0")),
            ClipboardBackend::X11
        );
        assert_eq!(
            select_backend(false, None, Some(":0")),
            ClipboardBackend::X11
        );
        assert_eq!(
            select_backend(false, None, None),
            ClipboardBackend::Unsupported
        );
    }

    #[test]
    fn clipboard_cmd_handles_success_empty_too_large_missing_and_timeout() {
        let mut ok_cmd = Command::new("sh");
        ok_cmd.args(["-c", "printf 'PNGDATA'"]);
        let bytes = run_clipboard_cmd(&mut ok_cmd, "sh", Duration::from_secs(2), 1024).unwrap();
        assert_eq!(bytes, b"PNGDATA");

        let mut empty_cmd = Command::new("sh");
        empty_cmd.args(["-c", "exit 1"]);
        assert_eq!(
            run_clipboard_cmd(&mut empty_cmd, "sh", Duration::from_secs(2), 1024),
            Err(ClipboardError::Empty)
        );

        let mut big_cmd = Command::new("sh");
        big_cmd.args(["-c", "printf '1234567890'"]);
        assert_eq!(
            run_clipboard_cmd(&mut big_cmd, "sh", Duration::from_secs(2), 5),
            Err(ClipboardError::TooLarge)
        );

        let mut missing_cmd = Command::new("/nonexistent/synthetic-clip-tool");
        assert_eq!(
            run_clipboard_cmd(&mut missing_cmd, "clip-tool", Duration::from_secs(2), 1024),
            Err(ClipboardError::MissingTool("clip-tool"))
        );

        let mut slow_cmd = Command::new("sh");
        slow_cmd.args(["-c", "sleep 5"]);
        assert_eq!(
            run_clipboard_cmd(&mut slow_cmd, "sh", Duration::from_millis(60), 1024),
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
