//! Copying an attachment from the Mac, and opening a file with the user's viewer.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::iter;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::imsg::child::{CommandSpawner, sh_quote, ssh_command};

/// How much of a copy's stderr is kept: only its end explains a failed exit.
const STDERR_TAIL: usize = 4096;
/// How long a copy child may outlive its stdout before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);
const EXIT_POLL: Duration = Duration::from_millis(20);
/// How long `copy_from` waits for stderr to close after the child exits. Bounded, because an
/// inherited pipe (such as an ssh master) can stay open past the child's exit.
const STDERR_GRACE: Duration = Duration::from_secs(1);

/// Tells the part files of copies apart within one process; the process id tells processes apart.
static COPIES: AtomicU64 = AtomicU64::new(0);

/// The longest file name, in bytes, that the file systems a cache sits on take.
pub(crate) const NAME_MAX: usize = 255;
/// The longest leading `.` plus `.<pid>.<n>.part` a copy adds to the name it is kept under: both
/// numbers at their widest.
pub(crate) const PART_SUFFIX_MAX: usize = "..4294967295.18446744073709551615.part".len();
/// Windows legacy `MAX_PATH` limit minus the trailing NUL character.
pub(crate) const WINDOWS_MAX_PATH: usize = 259;
/// Cap on the `<guid>-<index>` directory component when enforcing `WINDOWS_MAX_PATH` so enough
/// room stays available for the attachment filename and `.part` suffix.
const WINDOWS_DIR_MAX: usize = 64;
const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Why an attachment did not open.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttachError {
    #[error("the file is gone from the Mac")]
    Missing,
    /// imsg named a file outside the Messages attachments folder, or did not say where that
    /// folder is.
    #[error("the file is not in the Messages attachments folder")]
    OutsideMessages,
    /// The copy from the Mac failed. The text can name the file, so it is for the window and
    /// never for the log.
    #[error("the copy from the Mac failed: {0}")]
    Fetch(String),
    /// The viewer did not start. The text can name the file, so it is for the window and never
    /// for the log.
    #[error("the viewer did not start: {0}")]
    Open(String),
}

/// Copies a file from the Mac.
pub trait Fetcher: Send + Sync {
    /// Writes the file at `remote` on the Mac into `dest`, calling `progress` with the bytes
    /// written so far.
    ///
    /// # Errors
    /// Fails when the file cannot be read on the Mac or written to `dest`.
    fn fetch(
        &self,
        remote: &str,
        dest: &mut dyn Write,
        progress: &mut dyn FnMut(u64),
    ) -> io::Result<()>;
}

/// Opens a file on this machine for the user to look at.
pub trait Opener: Send + Sync {
    /// Returns once the viewer has started, not when the user closes it.
    ///
    /// # Errors
    /// Fails when the viewer cannot be started.
    fn open(&self, path: &Path) -> io::Result<()>;
}

/// Opens a file by running a command, such as `xdg-open` or `open -a Preview`, with the file's path
/// as its last argument. The command is split on whitespace and run without a shell, so a path
/// from the Mac needs no quoting and shell syntax in its name cannot run; a viewer whose own path
/// holds a space needs a wrapper script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOpener(pub String);

impl Opener for CommandOpener {
    fn open(&self, path: &Path) -> io::Result<()> {
        let mut words = self.0.split_whitespace();
        let program = words.next().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "the open command is empty")
        })?;
        let mut command = Command::new(program);
        command.args(words).arg(path);
        spawn_and_reap(&mut command)
    }
}

/// PowerShell snippet that opens `$env:TAPBACK_OPEN_PATH` via `ShellExecute` (`ProcessStartInfo`)
/// so PowerShell globbing and quoting never interpret characters such as `[` or `&` in file names.
pub(crate) const WINDOWS_OPEN_SCRIPT: &str = concat!(
    "$psi = New-Object System.Diagnostics.ProcessStartInfo\n",
    "$psi.FileName = $env:TAPBACK_OPEN_PATH\n",
    "$psi.UseShellExecute = $true\n",
    "[void][System.Diagnostics.Process]::Start($psi)",
);

/// Strips Windows extended-length verbatim prefixes (`\\?\` and `\\?\UNC\`) so `ShellExecute`
/// receives a regular Win32 or UNC path that Windows viewers accept.
pub(crate) fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"\\?\UNC\"))
    {
        return PathBuf::from(format!(r"\\{}", &raw[8..]));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Builds the PowerShell command specification used by [`WindowsOpener`] to open `path`.
pub(crate) fn windows_open_spec(
    path: &Path,
) -> (&'static str, Vec<&'static str>, (&'static str, OsString)) {
    (
        "powershell.exe",
        vec![
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            WINDOWS_OPEN_SCRIPT,
        ],
        (
            "TAPBACK_OPEN_PATH",
            strip_verbatim_prefix(path).into_os_string(),
        ),
    )
}

/// Opens a file on Windows using `ShellExecute` (`ProcessStartInfo`) via `powershell.exe`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WindowsOpener;

impl Opener for WindowsOpener {
    fn open(&self, path: &Path) -> io::Result<()> {
        let (program, args, (env_key, env_val)) = windows_open_spec(path);
        let mut command = Command::new(program);
        command.args(args).env(env_key, env_val);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        spawn_and_reap(&mut command)
    }
}

fn spawn_and_reap(command: &mut Command) -> io::Result<()> {
    // No stdio: a viewer writing to the terminal would draw over the window.
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // A viewer can run for as long as the user looks; waiting on a thread of its own reaps it
    // without holding up the session.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Copies files from the Mac by running `cat` there over ssh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshFetcher {
    host: String,
}

impl SshFetcher {
    #[must_use]
    pub fn new(host: &str) -> Self {
        Self {
            host: host.to_owned(),
        }
    }
}

impl Fetcher for SshFetcher {
    fn fetch(
        &self,
        remote: &str,
        dest: &mut dyn Write,
        progress: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        let ssh = fetch_command(&self.host, remote);
        copy_from(Command::new(&ssh.program).args(&ssh.args), dest, progress)
    }
}

/// The command line that copies `remote` from `host`, program first. It runs ssh with the link's
/// options, so a copy from a Mac that stops answering ends as the link would rather than hang, and
/// `--` keeps `cat` from reading the path as an option.
#[must_use]
pub fn ssh_fetch_argv(host: &str, remote: &str) -> Vec<String> {
    let ssh = fetch_command(host, remote);
    iter::once(ssh.program).chain(ssh.args).collect()
}

fn fetch_command(host: &str, remote: &str) -> CommandSpawner {
    ssh_command(host, &format!("cat -- {}", sh_quote(remote)))
}

/// Runs `command` and copies its stdout into `dest`. A failed exit is reported with the last line
/// of its stderr, which says why.
pub(crate) fn copy_from(
    command: &mut Command,
    dest: &mut dyn Write,
    progress: &mut dyn FnMut(u64),
) -> io::Result<()> {
    copy_from_with_timeouts(command, dest, progress, EXIT_GRACE, STDERR_GRACE)
}

fn copy_from_with_timeouts(
    command: &mut Command,
    dest: &mut dyn Write,
    progress: &mut dyn FnMut(u64),
    exit_grace: Duration,
    stderr_grace: Duration,
) -> io::Result<()> {
    // No stdin: ssh would otherwise read keys meant for the window.
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(io::Error::other("child pipes missing"));
    };
    // Read beside the copy: a child that filled the stderr pipe would stop writing stdout, and
    // the copy would wait for it forever.
    let (err_tx, err_rx) = mpsc::channel();
    let errors = thread::spawn(move || {
        let line = last_line(stderr);
        let _ = err_tx.send(line);
    });
    let copied = copy_counting(&mut stdout, dest, progress);
    drop(stdout);
    if copied.is_err() {
        // The copy is lost, so the rest of the file is not worth waiting for.
        let _ = child.kill();
    }
    let status = wait_bounded(&mut child, exit_grace)?;
    let detail = match err_rx.recv_timeout(stderr_grace) {
        Ok(detail) => {
            let _ = errors.join();
            detail
        }
        Err(RecvTimeoutError::Disconnected) => {
            // A reader that panicked leaves only the exit to go on.
            let _ = errors.join();
            None
        }
        Err(RecvTimeoutError::Timeout) => None,
    };
    copied?;
    check_exit(status, detail)
}

pub(crate) fn wait_bounded(child: &mut Child, within: Duration) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return child.wait();
        }
        thread::sleep(EXIT_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Turns a child's non-zero exit into an error carrying the last stderr line when present.
pub(crate) fn check_exit(status: process::ExitStatus, detail: Option<String>) -> io::Result<()> {
    if status.success() {
        return Ok(());
    }
    let exit = status.code().map_or_else(
        || "killed by a signal".to_owned(),
        |code| format!("exit {code}"),
    );
    Err(io::Error::other(match detail {
        Some(line) => format!("{line} ({exit})"),
        None => exit,
    }))
}

/// Copies `src` into `dest`, calling `progress` with the bytes copied so far after each chunk.
fn copy_counting(
    src: &mut dyn Read,
    dest: &mut dyn Write,
    progress: &mut dyn FnMut(u64),
) -> io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    let mut done = 0;
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dest.write_all(&buf[..n])?;
        done += n as u64;
        progress(done);
    }
}

/// The last line of `stderr` with anything on it, read to the end.
pub(crate) fn last_line(mut stderr: impl Read) -> Option<String> {
    let mut tail = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                // Only the end is wanted, so a child that writes without end cannot grow this.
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

/// Splits an absolute remote Mac POSIX path on `/` without interpreting host-OS separators.
/// Rejects relative paths, NUL bytes, and any `..` traversal segment; ignores empty and `.`
/// segments.
fn posix_segments(path: &str) -> Option<Vec<&str>> {
    if !path.starts_with('/') || path.contains('\0') {
        return None;
    }
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            _ => segments.push(segment),
        }
    }
    Some(segments)
}

/// The Messages attachments folder: `Attachments` beside the database imsg reads. `None` when
/// the database path names no folder. Parsed with POSIX `/` rules on every OS because the path
/// comes from the Mac.
#[must_use]
pub fn messages_dir(database_path: &str) -> Option<PathBuf> {
    let mut segments = posix_segments(database_path)?;
    segments.pop()?;
    segments.push("Attachments");
    Some(PathBuf::from(format!("/{}", segments.join("/"))))
}

/// `original` as a path, when it names a file in `attachments_dir`. Nothing outside that folder is
/// copied or opened: the path comes from the Mac's database, and one that strayed, as to
/// `chat.db`, would hand the cache or the viewer a file that is no attachment. Validated with POSIX
/// `/` rules on every OS so host separators cannot accept or mangle remote Mac paths.
///
/// # Errors
/// `OutsideMessages` when `original` is relative, holds a `..` or NUL, or is not under the
/// folder.
pub fn validate(original: &str, attachments_dir: &Path) -> Result<PathBuf, AttachError> {
    let Some(dir_segments) = attachments_dir.to_str().and_then(posix_segments) else {
        return Err(AttachError::OutsideMessages);
    };
    let Some(orig_segments) = posix_segments(original) else {
        return Err(AttachError::OutsideMessages);
    };
    if !dir_segments.is_empty()
        && orig_segments.len() > dir_segments.len()
        && orig_segments.starts_with(&dir_segments)
    {
        Ok(PathBuf::from(original))
    } else {
        Err(AttachError::OutsideMessages)
    }
}

/// Where the copy of attachment `index` of message `message_guid` is kept:
/// `<cache_dir>/attachments/<guid>-<index>/<name>`. The guid and the name come from the Mac, so
/// each loses its path separators, control and Windows-disallowed characters, and leading dots: a
/// `/` or `..` would place the file outside the cache, and a leading dot would hide it. A name with
/// nothing left becomes `attachment`, a guid `message`. A name too long to take the part file's
/// suffix (or Windows' `MAX_PATH` budget) is cut to fit.
#[must_use]
pub fn cache_path(
    cache_dir: &Path,
    message_guid: &str,
    index: usize,
    transfer_name: &str,
) -> PathBuf {
    cache_path_with_budget(
        cache_dir,
        message_guid,
        index,
        transfer_name,
        cfg!(windows).then_some(WINDOWS_MAX_PATH),
    )
}

/// Computes `<cache_dir>/attachments/<guid>-<index>/<name>` while capping total `.part` path
/// length to `max_path` when provided.
pub(crate) fn cache_path_with_budget(
    cache_dir: &Path,
    message_guid: &str,
    index: usize,
    transfer_name: &str,
    max_path: Option<usize>,
) -> PathBuf {
    let guid = cache_name(message_guid, "message");
    let dir_budget = if max_path.is_some() {
        WINDOWS_DIR_MAX
    } else {
        NAME_MAX
    };
    let dir = fitted_with_suffix(&guid, &format!("-{index}"), dir_budget);
    let parent = cache_dir.join("attachments").join(dir);
    let room = file_room(&parent, max_path);
    let name = cache_name(transfer_name, "attachment");
    parent.join(fitted_in(&name, room))
}

/// Remaining byte budget for a cached filename inside `parent` so `<parent>/.<name>.<pid>.<n>.part`
/// stays within both `NAME_MAX` and `max_path` when given.
pub(crate) fn file_room(parent: &Path, max_path: Option<usize>) -> usize {
    let max_name = NAME_MAX - PART_SUFFIX_MAX;
    match max_path {
        Some(limit) => {
            let parent_len = parent.to_string_lossy().len();
            limit
                .saturating_sub(parent_len + 1 + PART_SUFFIX_MAX)
                .min(max_name)
                .max(1)
        }
        None => max_name,
    }
}

fn trim_trailing_dots_and_spaces(s: &str) -> &str {
    s.trim_end_matches(['.', ' '])
}

fn is_windows_reserved(stem: &str) -> bool {
    WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

fn ensure_not_reserved(candidate: String, room: usize) -> String {
    let first_dot = candidate.find('.');
    let stem = first_dot.map_or(candidate.as_str(), |i| &candidate[..i]);
    if !is_windows_reserved(stem) {
        return candidate;
    }
    let rest = first_dot.map_or("", |i| &candidate[i..]);
    if candidate.len() < room {
        return format!("_{candidate}");
    }
    // Reserved stems are 3-4 ASCII bytes, so dropping one byte leaves a non-empty ASCII prefix.
    let shortened = trim_trailing_dots_and_spaces(&stem[..stem.len() - 1]);
    format!("_{shortened}{rest}")
}

fn fit_trimmed(raw: &str, room: usize, fallback: &str) -> String {
    let cut = trim_trailing_dots_and_spaces(&raw[..raw.floor_char_boundary(room)]);
    if cut.is_empty() {
        let fallback_end = fallback.floor_char_boundary(room);
        fallback[..fallback_end].to_owned()
    } else {
        ensure_not_reserved(cut.to_owned(), room)
    }
}

/// Fits `<stem><suffix>` into `room` UTF-8 bytes while keeping `suffix` intact when possible.
pub(crate) fn fitted_with_suffix(stem: &str, suffix: &str, room: usize) -> String {
    if let Some(stem_room) = room.checked_sub(suffix.len()) {
        let end = stem.floor_char_boundary(stem_room);
        if end > 0 {
            return format!("{}{suffix}", &stem[..end]);
        }
    }
    let combined = format!("{stem}{suffix}");
    fit_trimmed(&combined, room, "message")
}

/// `name` cut, at a char, so that `.<name>.<pid>.<n>.part` fits in a file name: a copy is written
/// under that name first, and one the file system refuses fails every copy of the attachment. The
/// extension stays, since a viewer goes by it.
pub(crate) fn fitted(name: &str) -> String {
    fitted_in(name, NAME_MAX - PART_SUFFIX_MAX)
}

/// Cuts `name` on a UTF-8 char boundary to fit within `room` bytes, keeping the extension when
/// room allows and trimming trailing spaces/dots exposed by truncation.
pub(crate) fn fitted_in(name: &str, room: usize) -> String {
    if name.len() <= room {
        return name.to_owned();
    }
    let (stem, extension) = name.rfind('.').map_or((name, ""), |dot| name.split_at(dot));
    let end = stem.floor_char_boundary(room.saturating_sub(extension.len()));
    let trimmed_stem = trim_trailing_dots_and_spaces(&stem[..end]);
    if trimmed_stem.is_empty() {
        fit_trimmed(name, room, "attachment")
    } else {
        ensure_not_reserved(format!("{trimmed_stem}{extension}"), room)
    }
}

/// `name` as one plain cache-safe file name on both POSIX and Windows NTFS, or `fallback` when
/// nothing of it is left.
pub(crate) fn cache_name(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '/' | '\\' | '\0' | '<' | '>' | ':' | '"' | '|' | '?' | '*'
                )
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('.').trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    if is_windows_reserved(stem) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// `name` as one plain file name, or `fallback` when nothing of it is left.
pub(crate) fn plain_name(name: &str, fallback: &str) -> String {
    let joined: String = name
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0'))
        .collect();
    match joined.trim_start_matches('.') {
        "" => fallback.to_owned(),
        plain => plain.to_owned(),
    }
}

/// Allocates a unique hidden part-file path beside `dest`: `.<name>.<pid>.<n>.part`.
/// Real cached files strip leading dots, so a user attachment ending in `.part` cannot collide
/// with temp-file sweeping in `cache::prune`.
pub(crate) fn unique_part_path(dest: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(dest.file_name().unwrap_or_default());
    let n = COPIES.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}.{n}.part", process::id()));
    dest.with_file_name(name)
}

/// Copies `remote` to `dest` with `fetcher`: into `.<name>.<pid>.<n>.part`, renamed to `dest` once
/// whole. A file at `dest` is then always a finished copy, which another window or a later open
/// can use as it is. The part file's name is this copy's alone, so two windows, or two sessions
/// in one process, copying the same attachment at once never write into one file or rename the
/// other's away; whichever finishes second finds `dest` in place and succeeds too.
///
/// # Errors
/// Fails when the copy fails or the cache cannot be written. No part file is left behind.
pub(crate) fn fetch_into(
    fetcher: &dyn Fetcher,
    remote: &str,
    dest: &Path,
    progress: &mut dyn FnMut(u64),
) -> io::Result<()> {
    let part = unique_part_path(dest);
    let copied = create_part_file(dest, &part, |_| {})
        .and_then(|mut file| {
            fetcher.fetch(remote, &mut file, progress)?;
            // On disk before the rename, so a crash cannot leave a short file that looks whole.
            file.sync_all()
        })
        .and_then(|()| put_in_place(&part, dest));
    // Still there after a failure, or when another copy got there first. Nothing reads a part
    // file, so one left behind would only take up room; the name is this copy's alone, so the
    // removal touches no other copy.
    let _ = fs::remove_file(&part);
    #[cfg(windows)]
    if copied.is_ok() {
        write_zone_identifier(dest);
    }
    copied
}

/// Marks downloaded remote attachments with the Internet zone ADS (`ZoneId=3`) on NTFS so
/// Windows Shell respects download trust boundaries; best-effort on non-NTFS filesystems.
#[cfg(windows)]
fn write_zone_identifier(dest: &Path) {
    let mut ads = OsString::from(dest.as_os_str());
    ads.push(":Zone.Identifier");
    let _ = fs::write(ads, b"[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// Creates `dest`'s parent folder and opens `part`, retrying `NotFound` in case `cache::prune`
/// removed the newly created empty directory before `File::create` ran.
fn create_part_file(
    dest: &Path,
    part: &Path,
    mut before_create: impl FnMut(&Path),
) -> io::Result<File> {
    const MAX_ATTEMPTS: usize = 3;
    let folder = dest.parent();
    for attempt in 0..MAX_ATTEMPTS {
        if let Some(folder) = folder {
            create_private(folder)?;
            before_create(folder);
        }
        match File::create(part) {
            Ok(file) => return Ok(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound && attempt + 1 < MAX_ATTEMPTS => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Creates `folder` and every missing folder above it, on unix for the user alone: a copy can be
/// any photo or file sent to the user, and other local users can reach the cache.
pub(crate) fn create_private(folder: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(folder)
}

/// Renames the whole copy at `part` to `dest`. A file already at `dest` is another copy of the
/// same attachment that finished first, as whole as this one, so it stands and counts as this
/// copy's success.
pub(crate) fn put_in_place(part: &Path, dest: &Path) -> io::Result<()> {
    if dest.is_file() {
        return Ok(());
    }
    match fs::rename(part, dest) {
        // A platform that will not replace a file a viewer holds open fails the rename; a file
        // there by then is still another copy that finished first.
        Err(_) if dest.is_file() => Ok(()),
        renamed => renamed,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use super::*;

    const ATTACHMENTS: &str = "/Users/example/Library/Messages/Attachments";

    fn wait_for(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(Instant::now() < deadline, "the program never ran");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn command_opener_runs_the_program_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opened file");
        #[cfg(unix)]
        let opener = CommandOpener("touch".to_owned());
        #[cfg(windows)]
        let opener = CommandOpener("cmd.exe /C copy /Y NUL".to_owned());
        opener.open(&path).unwrap();
        wait_for(&path);
    }

    #[test]
    fn command_opener_passes_its_arguments() {
        let dir = tempfile::tempdir().unwrap();
        // Only `-p` (Unix) / `cmd.exe /C md` (Windows) makes both levels, so the inner directory
        // shows the arguments arrived intact even when the path contains spaces.
        let path = dir.path().join("a b").join("c");
        #[cfg(unix)]
        let opener = CommandOpener("mkdir  -p".to_owned());
        #[cfg(windows)]
        let opener = CommandOpener("cmd.exe  /C  md".to_owned());
        opener.open(&path).unwrap();
        wait_for(&path);
    }

    #[test]
    fn command_opener_without_its_program_fails() {
        #[cfg(windows)]
        let opener = CommandOpener(r"C:\nonexistent\synthetic-viewer --flag".to_owned());
        #[cfg(not(windows))]
        let opener = CommandOpener("/nonexistent/synthetic-viewer --flag".to_owned());
        let err = opener.open(Path::new("synthetic.jpg")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = CommandOpener("  ".to_owned())
            .open(Path::new("synthetic.jpg"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn windows_opener_spec_strips_verbatim_prefixes_and_uses_env_var() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Users\me\photo.jpg")),
            Path::new(r"C:\Users\me\photo.jpg")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\photo.jpg")),
            Path::new(r"\\server\share\photo.jpg")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\unc\server\share\photo.jpg")),
            Path::new(r"\\server\share\photo.jpg")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\server\share\photo.jpg")),
            Path::new(r"\\server\share\photo.jpg")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\Users\me\a [1] & $x.jpg")),
            Path::new(r"C:\Users\me\a [1] & $x.jpg")
        );

        let (program, args, (env_key, env_val)) =
            windows_open_spec(Path::new(r"\\?\C:\Users\me\a [1] & $x.jpg"));
        assert_eq!(program, "powershell.exe");
        assert_eq!(
            args,
            vec![
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                WINDOWS_OPEN_SCRIPT,
            ]
        );
        assert!(WINDOWS_OPEN_SCRIPT.contains("ProcessStartInfo"));
        assert!(WINDOWS_OPEN_SCRIPT.contains("UseShellExecute"));
        assert!(WINDOWS_OPEN_SCRIPT.contains("$env:TAPBACK_OPEN_PATH"));
        assert!(!WINDOWS_OPEN_SCRIPT.contains("-LiteralPath"));
        assert_eq!(env_key, "TAPBACK_OPEN_PATH");
        assert_eq!(env_val, OsString::from(r"C:\Users\me\a [1] & $x.jpg"));

        let (_, _, (unc_key, unc_val)) =
            windows_open_spec(Path::new(r"\\?\UNC\server\share\photo.jpg"));
        assert_eq!(unc_key, "TAPBACK_OPEN_PATH");
        assert_eq!(unc_val, OsString::from(r"\\server\share\photo.jpg"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_open_script_parses_cleanly_in_powershell() {
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$errs = $null; [void][System.Management.Automation.Language.Parser]::ParseInput($env:TAPBACK_SCRIPT, [ref]$null, [ref]$errs); if ($errs.Count -gt 0) { $errs | ForEach-Object { [Console]::Error.WriteLine($_.ToString()) }; exit 1 }",
            ])
            .env("TAPBACK_SCRIPT", WINDOWS_OPEN_SCRIPT)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "PowerShell AST parse failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn messages_dir_is_beside_the_database() {
        assert_eq!(
            messages_dir("/Users/example/Library/Messages/chat.db"),
            Some(PathBuf::from(ATTACHMENTS))
        );
        assert_eq!(
            messages_dir("/Users/example/Library/Messages/chat.db/"),
            Some(PathBuf::from(ATTACHMENTS))
        );
        assert_eq!(
            messages_dir("/Users/example/Library/Messages/./chat.db"),
            Some(PathBuf::from(ATTACHMENTS))
        );
        assert_eq!(
            messages_dir("/chat.db"),
            Some(PathBuf::from("/Attachments"))
        );
        assert_eq!(messages_dir("/"), None);
        assert_eq!(messages_dir("chat.db"), None);
        assert_eq!(messages_dir("relative/chat.db"), None);
        assert_eq!(messages_dir("/Users/example/../chat.db"), None);
        assert_eq!(messages_dir("/Users/example/chat\0.db"), None);
        assert_eq!(messages_dir(""), None);
    }

    #[test]
    fn validate_rejects_escape() {
        let dir = Path::new(ATTACHMENTS);
        let inside = format!("{ATTACHMENTS}/ab/11/IMG_0001.heic");
        assert_eq!(validate(&inside, dir), Ok(PathBuf::from(&inside)));
        let with_dot = format!("{ATTACHMENTS}/ab/./IMG_0001.heic");
        assert_eq!(validate(&with_dot, dir), Ok(PathBuf::from(&with_dot)));
        for outside in [
            format!("{ATTACHMENTS}/../chat.db"),
            format!("{ATTACHMENTS}/ab/../../chat.db"),
            format!("{ATTACHMENTS}/"),
            format!("{ATTACHMENTS}/."),
            format!("{ATTACHMENTS}/ab\0/IMG_0001.heic"),
            r"\Users\example\Library\Messages\Attachments\ab\IMG_0001.heic".to_owned(),
            "/etc/passwd".to_owned(),
            "Library/Messages/Attachments/ab/11/IMG_0001.heic".to_owned(),
            "~/Library/Messages/Attachments/ab/11/IMG_0001.heic".to_owned(),
            format!("{ATTACHMENTS}Elsewhere/IMG_0001.heic"),
            ATTACHMENTS.to_owned(),
            String::new(),
        ] {
            assert_eq!(
                validate(&outside, dir),
                Err(AttachError::OutsideMessages),
                "{outside}"
            );
        }
        assert_eq!(
            validate(&inside, Path::new("/Users/example/../Attachments")),
            Err(AttachError::OutsideMessages)
        );
        assert_eq!(
            validate("/etc/passwd", Path::new("/")),
            Err(AttachError::OutsideMessages)
        );
        assert_eq!(
            validate("/etc/passwd", Path::new("/.")),
            Err(AttachError::OutsideMessages)
        );
    }

    #[test]
    fn cache_path_sanitizes_names() {
        let cache = Path::new("/synthetic/cache");
        let at = |guid: &str, index: usize, name: &str| cache_path(cache, guid, index, name);
        let expected = |tail: &str| Path::new("/synthetic/cache/attachments").join(tail);
        assert_eq!(
            at("MSG-0003", 0, "IMG_0001.heic"),
            expected("MSG-0003-0/IMG_0001.heic")
        );
        assert_eq!(at("MSG-0003", 1, "../x"), expected("MSG-0003-1/x"));
        assert_eq!(at("MSG-0003", 0, ".hidden"), expected("MSG-0003-0/hidden"));
        assert_eq!(at("MSG-0003", 0, ""), expected("MSG-0003-0/attachment"));
        assert_eq!(at("MSG-0003", 0, "..."), expected("MSG-0003-0/attachment"));
        assert_eq!(
            at("MSG-0003", 0, r"a/b\c.jpg"),
            expected("MSG-0003-0/abc.jpg")
        );
        assert_eq!(at("../..", 2, "x.jpg"), expected("message-2/x.jpg"));
        assert_eq!(at(".a/../b", 0, "x.jpg"), expected("a..b-0/x.jpg"));
        assert_eq!(
            at("MSG\0-0003", 0, "a\0b.jpg"),
            expected("MSG-0003-0/ab.jpg")
        );
        assert_eq!(at("\0\0", 0, "\0"), expected("message-0/attachment"));
    }

    #[test]
    fn cache_name_sanitizes_windows_illegal_chars_and_reserved_names() {
        for (input, fallback, expected) in [
            ("p:0/MSG-0001", "message", "p0MSG-0001"),
            ("a<b>c:d\"e|f?g*h.jpg", "attachment", "abcdefgh.jpg"),
            ("photo.jpg   ", "attachment", "photo.jpg"),
            ("photo...", "attachment", "photo"),
            ("photo. . ", "attachment", "photo"),
            ("a\nb\tc\x01.jpg", "attachment", "abc.jpg"),
            ("CON", "attachment", "_CON"),
            ("con.txt", "attachment", "_con.txt"),
            ("NUL.png", "attachment", "_NUL.png"),
            ("com1.jpg", "attachment", "_com1.jpg"),
            ("LPT9", "attachment", "_LPT9"),
            ("PRN", "attachment", "_PRN"),
            ("AUX.tar.gz", "attachment", "_AUX.tar.gz"),
            ("console.txt", "attachment", "console.txt"),
            ("COM0", "attachment", "COM0"),
            (":::", "attachment", "attachment"),
            ("   ", "message", "message"),
            ("...", "attachment", "attachment"),
            (" . . ", "attachment", "attachment"),
        ] {
            assert_eq!(
                cache_name(input, fallback),
                expected,
                "input={input:?} fallback={fallback:?}"
            );
        }
    }

    #[test]
    fn cache_path_fits_long_message_guid_within_name_max() {
        let cache = Path::new("/synthetic/cache");
        let long_guid = "é".repeat(150);
        let p0 = cache_path(cache, &long_guid, 0, "photo.heic");
        let p1 = cache_path(cache, &long_guid, 1, "photo.heic");
        assert_ne!(p0, p1);
        for (path, suffix) in [(&p0, "-0"), (&p1, "-1")] {
            let dir = path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap();
            assert!(dir.len() <= NAME_MAX, "{} bytes: {dir}", dir.len());
            assert!(dir.ends_with(suffix), "{dir}");
        }
    }

    /// The longest leading `.` plus `.<pid>.<n>.part` a copy can add to the name it is kept under.
    const LONGEST_PART: &str = "..4294967295.18446744073709551615.part";

    #[test]
    fn cache_path_cuts_a_long_name_at_a_char() {
        let cache = Path::new("/synthetic/cache");
        // Test the NAME_MAX filename cut directly, independent of Windows' total-path budget
        // (covered in cache_path_with_budget_keeps_part_path_under_windows_max_path).
        let name_of = |name: &str| {
            let path = cache_path_with_budget(cache, "MSG-0003", 0, name, None);
            path.file_name().unwrap().to_str().unwrap().to_owned()
        };
        // Each "é" is two bytes, so a cut at an odd byte would split one.
        let cases = [
            (
                format!("{}.heic", "é".repeat(150)),
                format!("{}.heic", "é".repeat(106)),
            ),
            ("é".repeat(150), "é".repeat(108)),
            // A dot early in a long name starts no extension worth keeping: kept whole, it would
            // leave nothing of the name before it.
            (
                format!("a.{}", "é".repeat(150)),
                format!("a.{}", "é".repeat(107)),
            ),
        ];
        for (long, expected) in cases {
            let cut = name_of(&long);
            assert!(cut.len() + LONGEST_PART.len() <= 255, "{} bytes", cut.len());
            assert_eq!(cut, expected);
        }
    }

    #[test]
    fn cache_path_with_budget_keeps_part_path_under_windows_max_path() {
        let win_cache = Path::new("/Users/example/AppData/Local/tapback/cache");
        let long_guid = "é".repeat(150);
        let long_name = format!("{}.heic", "é".repeat(120));

        let d0 = cache_path_with_budget(win_cache, &long_guid, 0, &long_name, Some(259));
        let d1 = cache_path_with_budget(win_cache, &long_guid, 1, &long_name, Some(259));
        assert_ne!(d0, d1);
        for dest in [&d0, &d1] {
            let part_len = unique_part_path(dest).to_string_lossy().len();
            assert!(part_len <= 259, "part length {part_len} > 259: {dest:?}");
            let name = dest.file_name().unwrap().to_str().unwrap();
            assert!(name.strip_suffix(".heic").is_some(), "{name}");
            assert!(!name.ends_with([' ', '.']), "{name}");
        }

        // Stem with trailing spaces/dots truncated right at the budget boundary.
        let space_stem = format!("{}   .pdf", "r".repeat(95));
        let dot_stem = format!("{}...b", "a".repeat(99));
        for (input, ext) in [(&space_stem, ".pdf"), (&dot_stem, ".b")] {
            let dest = cache_path_with_budget(win_cache, &long_guid, 0, input, Some(259));
            let part_len = unique_part_path(&dest).to_string_lossy().len();
            assert!(part_len <= 259, "part length {part_len} > 259: {dest:?}");
            let name = dest.file_name().unwrap().to_str().unwrap();
            assert!(name.ends_with(ext), "{name} should end with {ext}");
            assert!(!name.ends_with([' ', '.']), "{name}");
            let stem = name.strip_suffix(ext).unwrap();
            assert!(
                !stem.ends_with([' ', '.']),
                "stem ends with space/dot: {name}"
            );
        }

        // Exact short strings `"report   .pdf"` and `"a...b"` truncated at a tighter path budget.
        // Choose parent length so remaining room is 11 for `"report   .pdf"` (cuts into `"report "`)
        // and 4 for `"a...b"` (cuts into `"a."`).
        let deep_11 = PathBuf::from(format!("/{}", "d".repeat(190)));
        let dest_report = cache_path_with_budget(&deep_11, "MSG", 0, "report   .pdf", Some(259));
        assert!(unique_part_path(&dest_report).to_string_lossy().len() <= 259);
        assert_eq!(
            dest_report.file_name().unwrap().to_str().unwrap(),
            "report.pdf"
        );

        let deep_4 = PathBuf::from(format!("/{}", "d".repeat(197)));
        let dest_dots = cache_path_with_budget(&deep_4, "MSG", 0, "a...b", Some(259));
        assert!(unique_part_path(&dest_dots).to_string_lossy().len() <= 259);
        assert_eq!(dest_dots.file_name().unwrap().to_str().unwrap(), "a.b");

        // Truncating into a Windows-reserved stem protects the resulting filename.
        let deep_7 = PathBuf::from(format!("/{}", "d".repeat(194)));
        let dest_con = cache_path_with_budget(&deep_7, "MSG", 0, "console.txt", Some(259));
        assert!(unique_part_path(&dest_con).to_string_lossy().len() <= 259);
        assert_eq!(dest_con.file_name().unwrap().to_str().unwrap(), "_co.txt");

        let deep_10 = PathBuf::from(format!("/{}", "d".repeat(191)));
        let dest_con_sp = cache_path_with_budget(&deep_10, "MSG", 0, "con    .txt", Some(259));
        assert!(unique_part_path(&dest_con_sp).to_string_lossy().len() <= 259);
        assert_eq!(
            dest_con_sp.file_name().unwrap().to_str().unwrap(),
            "_con.txt"
        );

        // Very deep cache path exceeding 259 bytes still yields a valid non-empty filename.
        let ultra_deep = PathBuf::from(format!("/{}", "d".repeat(260)));
        let dest_ultra = cache_path_with_budget(&ultra_deep, "MSG", 0, "   .pdf", Some(259));
        let ultra_name = dest_ultra.file_name().unwrap().to_str().unwrap();
        assert_ne!(ultra_name, "");
        assert!(!ultra_name.ends_with([' ', '.']), "{ultra_name}");
    }

    #[test]
    fn a_copy_with_a_long_name_succeeds() {
        // Short enough for the file system on its own, too long with the part file's suffix.
        let name = format!("{}.heic", "é".repeat(120));
        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, &name);
        let fetcher = Chunks {
            chunks: vec![b"synthetic bytes"],
            fail: false,
        };
        fetch_into(&fetcher, "/remote", &dest, &mut |_| {}).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"synthetic bytes");
    }

    #[cfg(unix)]
    #[test]
    fn copies_are_kept_where_only_the_user_can_look() {
        use std::os::unix::fs::PermissionsExt;

        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, "IMG_0001.heic");
        let fetcher = Chunks {
            chunks: vec![b"synthetic bytes"],
            fail: false,
        };
        fetch_into(&fetcher, "/remote", &dest, &mut |_| {}).unwrap();
        for folder in [
            cache.path().join("attachments"),
            dest.parent().unwrap().to_owned(),
        ] {
            let mode = fs::metadata(&folder).unwrap().permissions().mode();
            assert_eq!(format!("{:o}", mode & 0o777), "700", "{}", folder.display());
        }
    }

    #[cfg(windows)]
    #[test]
    fn fetch_into_writes_mark_of_the_web_ads() {
        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, "IMG_0001.heic");
        let fetcher = Chunks {
            chunks: vec![b"synthetic bytes"],
            fail: false,
        };
        fetch_into(&fetcher, "/remote", &dest, &mut |_| {}).unwrap();
        let mut ads = OsString::from(dest.as_os_str());
        ads.push(":Zone.Identifier");
        let zone = fs::read_to_string(ads).unwrap();
        assert!(zone.contains("ZoneId=3"), "{zone:?}");
    }

    #[test]
    fn ssh_fetch_argv_quotes_path() {
        let argv = ssh_fetch_argv("mac", &format!("{ATTACHMENTS}/ab/it's here.heic"));
        assert_eq!(
            argv,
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
                r"cat -- '/Users/example/Library/Messages/Attachments/ab/it'\''s here.heic'",
            ]
        );
    }

    /// A stand-in for the ssh command: the copy's plumbing without a network.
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

    fn sleep_cmd() -> Command {
        #[cfg(unix)]
        {
            shell_cmd("sleep 30")
        }
        #[cfg(windows)]
        {
            shell_cmd("Start-Sleep -Seconds 30")
        }
    }

    #[test]
    fn a_copy_writes_stdout_and_reports_progress() {
        let mut dest = Vec::new();
        let mut reports = Vec::new();
        let mut progress = |done| reports.push(done);
        #[cfg(unix)]
        let mut cmd = shell_cmd("printf synthetic; printf ' bytes'");
        #[cfg(windows)]
        let mut cmd = shell_cmd(
            "[Console]::Write('synthetic'); [Console]::Out.Flush(); [Console]::Write(' bytes'); [Console]::Out.Flush()",
        );
        copy_from(&mut cmd, &mut dest, &mut progress).unwrap();
        assert_eq!(dest, b"synthetic bytes");
        assert_eq!(reports.last(), Some(&15));
        assert!(reports.is_sorted(), "{reports:?}");
    }

    #[test]
    fn a_failed_copy_says_why() {
        #[cfg(unix)]
        let mut fail_cmd = shell_cmd(
            "printf part; echo 'synthetic: first' >&2; \
             echo 'synthetic: no such file' >&2; echo >&2; exit 1",
        );
        #[cfg(windows)]
        let mut fail_cmd = shell_cmd(
            "[Console]::Write('part'); [Console]::Error.WriteLine('synthetic: first'); \
             [Console]::Error.WriteLine('synthetic: no such file'); [Console]::Error.WriteLine(''); exit 1",
        );
        let err = copy_from(&mut fail_cmd, &mut Vec::new(), &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "synthetic: no such file (exit 1)");
        let err = copy_from(&mut shell_cmd("exit 255"), &mut Vec::new(), &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "exit 255");
    }

    /// Writes `chunks`, then fails when `fail` is set.
    struct Chunks {
        chunks: Vec<&'static [u8]>,
        fail: bool,
    }

    impl Fetcher for Chunks {
        fn fetch(
            &self,
            _remote: &str,
            dest: &mut dyn Write,
            progress: &mut dyn FnMut(u64),
        ) -> io::Result<()> {
            let mut done = 0;
            for chunk in &self.chunks {
                dest.write_all(chunk)?;
                done += chunk.len() as u64;
                progress(done);
            }
            if self.fail {
                return Err(io::Error::other("synthetic: the link dropped"));
            }
            Ok(())
        }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_finished_copy_is_renamed_into_place() {
        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, "IMG_0001.heic");
        let fetcher = Chunks {
            chunks: vec![b"synthetic ", b"photo ", b"bytes"],
            fail: false,
        };
        let mut reports = Vec::new();
        fetch_into(&fetcher, "/remote", &dest, &mut |done| reports.push(done)).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"synthetic photo bytes");
        assert_eq!(reports, [10, 16, 21]);
        assert_eq!(entries(dest.parent().unwrap()), ["IMG_0001.heic"]);
    }

    #[test]
    fn a_failed_copy_leaves_nothing() {
        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, "IMG_0001.heic");
        let fetcher = Chunks {
            chunks: vec![b"synthetic "],
            fail: true,
        };
        let err = fetch_into(&fetcher, "/remote", &dest, &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "synthetic: the link dropped");
        assert_eq!(entries(dest.parent().unwrap()), Vec::<String>::new());
    }

    /// Writes its two chunks with a wait between them for every other copy sharing `between`, so
    /// the copies overlap as two windows' copies of one attachment can.
    struct Overlapping {
        between: Arc<Barrier>,
    }

    impl Fetcher for Overlapping {
        fn fetch(
            &self,
            _remote: &str,
            dest: &mut dyn Write,
            progress: &mut dyn FnMut(u64),
        ) -> io::Result<()> {
            dest.write_all(b"synthetic ")?;
            progress(10);
            self.between.wait();
            dest.write_all(b"bytes")?;
            progress(15);
            Ok(())
        }
    }

    #[test]
    fn copies_of_one_attachment_at_once_both_succeed() {
        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, "IMG_0001.heic");
        let between = Arc::new(Barrier::new(2));
        let copies: Vec<_> = (0..2)
            .map(|_| {
                let fetcher = Overlapping {
                    between: Arc::clone(&between),
                };
                let dest = dest.clone();
                thread::spawn(move || fetch_into(&fetcher, "/remote", &dest, &mut |_| {}))
            })
            .collect();
        for copy in copies {
            copy.join().unwrap().unwrap();
        }
        assert_eq!(fs::read(&dest).unwrap(), b"synthetic bytes");
        assert_eq!(entries(dest.parent().unwrap()), ["IMG_0001.heic"]);
    }

    #[test]
    fn a_copy_finished_elsewhere_first_stands() {
        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, "IMG_0001.heic");
        // A barrier of one waits for no other copy.
        let fetcher = Overlapping {
            between: Arc::new(Barrier::new(1)),
        };
        // What another window's copy put in place while this one ran.
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"synthetic other copy").unwrap();
        fetch_into(&fetcher, "/remote", &dest, &mut |_| {}).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"synthetic other copy");
        assert_eq!(entries(dest.parent().unwrap()), ["IMG_0001.heic"]);
    }

    #[test]
    fn unique_part_path_uses_leading_dot_and_retries_enoent_on_pruned_dir() {
        let cache = tempfile::tempdir().unwrap();
        let dest = cache_path(cache.path(), "MSG-0003", 0, "archive.part");
        let part = unique_part_path(&dest);
        let name = part.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".archive.part."), "{name}");
        assert!(name.as_bytes().ends_with(b".part"), "{name}");

        let mut removed_once = false;
        let file = create_part_file(&dest, &part, |folder| {
            if !removed_once {
                removed_once = true;
                // Simulate cache::prune removing the empty directory before File::create.
                fs::remove_dir(folder).unwrap();
            }
        })
        .unwrap();
        drop(file);
        assert!(part.is_file());
    }

    #[test]
    fn wait_bounded_kills_lingering_child() {
        let mut child = sleep_cmd()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let status = wait_bounded(&mut child, Duration::from_millis(100)).unwrap();
        assert!(!status.success());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    // Relies on POSIX fd redirection (`1>&-`, `2>&2`) and Unix signal termination status.
    #[cfg(unix)]
    #[test]
    fn copy_from_bounds_lingering_child_and_inherited_stderr() {
        // Child closes stdout (fd 1) then sleeps: must be killed after exit_grace.
        let started = Instant::now();
        let err = copy_from_with_timeouts(
            &mut shell_cmd("printf ok; exec 1>&-; sleep 30"),
            &mut Vec::new(),
            &mut |_| {},
            Duration::from_millis(100),
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(err.to_string().contains("killed by a signal"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));

        // Background grandchild keeps stderr open after the child exits: must not hang.
        let started = Instant::now();
        let mut dest = Vec::new();
        copy_from_with_timeouts(
            &mut shell_cmd("printf done; (sleep 5 >/dev/null 2>&2) & exit 0"),
            &mut dest,
            &mut |_| {},
            Duration::from_millis(500),
            Duration::from_millis(100),
        )
        .unwrap();
        assert_eq!(dest, b"done");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
