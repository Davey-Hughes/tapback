//! Copying an attachment from the Mac, and opening a file with the user's viewer.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::iter;
use std::path::{Component, Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use crate::imsg::child::{CommandSpawner, sh_quote, ssh_command};

/// How much of a copy's stderr is kept: only its end explains a failed exit.
const STDERR_TAIL: usize = 4096;

/// Tells the part files of copies apart within one process; the process id tells processes apart.
static COPIES: AtomicU64 = AtomicU64::new(0);

/// The longest file name, in bytes, that the file systems a cache sits on take.
pub(crate) const NAME_MAX: usize = 255;
/// The longest `.<pid>.<n>.part` a copy adds to the name it is kept under: both numbers at their
/// widest.
pub(crate) const PART_SUFFIX_MAX: usize = ".4294967295.18446744073709551615.part".len();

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
        // No stdio: a viewer writing to the terminal would draw over the window.
        let mut child = Command::new(program)
            .args(words)
            .arg(path)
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
    let errors = thread::spawn(move || last_line(stderr));
    let copied = copy_counting(&mut stdout, dest, progress);
    if copied.is_err() {
        // The copy is lost, so the rest of the file is not worth waiting for.
        let _ = child.kill();
    }
    let status = child.wait()?;
    // A reader that panicked leaves only the exit to go on.
    let detail = errors.join().ok().flatten();
    copied?;
    check_exit(status, detail)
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

/// The Messages attachments folder: `Attachments` beside the database imsg reads. `None` when
/// the database path names no folder.
#[must_use]
pub fn messages_dir(database_path: &str) -> Option<PathBuf> {
    let folder = Path::new(database_path).parent()?;
    (!folder.as_os_str().is_empty()).then(|| folder.join("Attachments"))
}

/// `original` as a path, when it names a file in `attachments_dir`. Nothing outside that folder is
/// copied or opened: the path comes from the Mac's database, and one that strayed, as to
/// `chat.db`, would hand the cache or the viewer a file that is no attachment.
///
/// # Errors
/// `OutsideMessages` when `original` is relative, holds a `..`, or is not under the folder.
pub fn validate(original: &str, attachments_dir: &Path) -> Result<PathBuf, AttachError> {
    let path = Path::new(original);
    // `strip_prefix` compares whole components, so a sibling folder whose name only starts the
    // same does not pass; a `..` after the prefix would still climb out, so it is refused apart.
    let inside = path.is_absolute()
        && !path.components().any(|part| part == Component::ParentDir)
        && path
            .strip_prefix(attachments_dir)
            .is_ok_and(|rest| !rest.as_os_str().is_empty());
    if inside {
        Ok(path.to_path_buf())
    } else {
        Err(AttachError::OutsideMessages)
    }
}

/// Where the copy of attachment `index` of message `message_guid` is kept:
/// `<cache_dir>/attachments/<guid>-<index>/<name>`. The guid and the name come from the Mac, so
/// each loses its path separators and leading dots: a `/` or `..` would place the file outside
/// the cache, and a leading dot would hide it. A name with nothing left becomes `attachment`, a
/// guid `message`. A name too long to take the part file's suffix is cut to fit.
#[must_use]
pub fn cache_path(
    cache_dir: &Path,
    message_guid: &str,
    index: usize,
    transfer_name: &str,
) -> PathBuf {
    cache_dir
        .join("attachments")
        .join(format!("{}-{index}", plain_name(message_guid, "message")))
        .join(fitted(&plain_name(transfer_name, "attachment")))
}

/// `name` cut, at a char, so that `<name>.<pid>.<n>.part` fits in a file name: a copy is written
/// under that name first, and one the file system refuses fails every copy of the attachment. The
/// extension stays, since a viewer goes by it.
pub(crate) fn fitted(name: &str) -> String {
    let room = NAME_MAX - PART_SUFFIX_MAX;
    if name.len() <= room {
        return name.to_owned();
    }
    let (stem, extension) = name.rfind('.').map_or((name, ""), |dot| name.split_at(dot));
    let end = stem.floor_char_boundary(room.saturating_sub(extension.len()));
    if end == 0 {
        // An extension that long is no extension: kept whole, it would leave none of the stem.
        return name[..name.floor_char_boundary(room)].to_owned();
    }
    format!("{}{extension}", &stem[..end])
}

/// `name` as one plain file name, or `fallback` when nothing of it is left.
pub(crate) fn plain_name(name: &str, fallback: &str) -> String {
    let joined: String = name.chars().filter(|c| !matches!(c, '/' | '\\')).collect();
    match joined.trim_start_matches('.') {
        "" => fallback.to_owned(),
        plain => plain.to_owned(),
    }
}

/// Allocates a unique part-file path beside `dest`: `<dest>.<pid>.<n>.part`.
pub(crate) fn unique_part_path(dest: &Path) -> PathBuf {
    let mut part = dest.as_os_str().to_owned();
    let n = COPIES.fetch_add(1, Ordering::Relaxed);
    part.push(format!(".{}.{n}.part", process::id()));
    PathBuf::from(part)
}

/// Copies `remote` to `dest` with `fetcher`: into `<dest>.<pid>.<n>.part`, renamed to `dest` once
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
    if let Some(folder) = dest.parent() {
        create_private(folder)?;
    }
    let part = unique_part_path(dest);
    let copied = File::create(&part)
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
    copied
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
        let path = dir.path().join("opened");
        CommandOpener("touch".to_owned()).open(&path).unwrap();
        wait_for(&path);
    }

    #[test]
    fn command_opener_passes_its_arguments() {
        let dir = tempfile::tempdir().unwrap();
        // Only `-p` makes both levels, so the inner directory shows the argument arrived.
        let path = dir.path().join("a").join("b");
        CommandOpener("mkdir  -p".to_owned()).open(&path).unwrap();
        wait_for(&path);
    }

    #[test]
    fn command_opener_without_its_program_fails() {
        let opener = CommandOpener("/nonexistent/synthetic-viewer --flag".to_owned());
        let err = opener.open(Path::new("synthetic.jpg")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = CommandOpener("  ".to_owned())
            .open(Path::new("synthetic.jpg"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn messages_dir_is_beside_the_database() {
        assert_eq!(
            messages_dir("/Users/example/Library/Messages/chat.db"),
            Some(PathBuf::from(ATTACHMENTS))
        );
        assert_eq!(messages_dir("chat.db"), None);
        assert_eq!(messages_dir(""), None);
    }

    #[test]
    fn validate_rejects_escape() {
        let dir = Path::new(ATTACHMENTS);
        let inside = format!("{ATTACHMENTS}/ab/11/IMG_0001.heic");
        assert_eq!(validate(&inside, dir), Ok(PathBuf::from(&inside)));
        for outside in [
            format!("{ATTACHMENTS}/../chat.db"),
            format!("{ATTACHMENTS}/ab/../../chat.db"),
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
    }

    /// The longest `.<pid>.<n>.part` a copy can add to the name it is kept under.
    const LONGEST_PART: &str = ".4294967295.18446744073709551615.part";

    #[test]
    fn cache_path_cuts_a_long_name_at_a_char() {
        let cache = Path::new("/synthetic/cache");
        let name_of = |name: &str| {
            let path = cache_path(cache, "MSG-0003", 0, name);
            path.file_name().unwrap().to_str().unwrap().to_owned()
        };
        // Each "é" is two bytes, so a cut at an odd byte would split one.
        let cases = [
            (
                format!("{}.heic", "é".repeat(150)),
                format!("{}.heic", "é".repeat(106)),
            ),
            ("é".repeat(150), "é".repeat(109)),
            // A dot early in a long name starts no extension worth keeping: kept whole, it would
            // leave nothing of the name before it.
            (
                format!("a.{}", "é".repeat(150)),
                format!("a.{}", "é".repeat(108)),
            ),
        ];
        for (long, expected) in cases {
            let cut = name_of(&long);
            assert!(cut.len() + LONGEST_PART.len() <= 255, "{} bytes", cut.len());
            assert_eq!(cut, expected);
        }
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
    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_copy_writes_stdout_and_reports_progress() {
        let mut dest = Vec::new();
        let mut reports = Vec::new();
        let mut progress = |done| reports.push(done);
        copy_from(
            &mut sh("printf synthetic; printf ' bytes'"),
            &mut dest,
            &mut progress,
        )
        .unwrap();
        assert_eq!(dest, b"synthetic bytes");
        assert_eq!(reports.last(), Some(&15));
        assert!(reports.is_sorted(), "{reports:?}");
    }

    #[test]
    fn a_failed_copy_says_why() {
        let script = "printf part; echo 'synthetic: first' >&2; \
                      echo 'synthetic: no such file' >&2; echo >&2; exit 1";
        let err = copy_from(&mut sh(script), &mut Vec::new(), &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "synthetic: no such file (exit 1)");
        let err = copy_from(&mut sh("exit 255"), &mut Vec::new(), &mut |_| {}).unwrap_err();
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
}
