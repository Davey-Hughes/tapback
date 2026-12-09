//! Copying an attachment from the Mac, and opening a file with the user's viewer.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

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

/// Opens a file by running a program, such as `xdg-open`, with the file's path as its one
/// argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOpener(pub String);

impl Opener for CommandOpener {
    fn open(&self, path: &Path) -> io::Result<()> {
        // No stdio: a viewer writing to the terminal would draw over the window.
        let mut child = Command::new(&self.0)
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn command_opener_runs_the_program_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opened");
        CommandOpener("touch".to_owned()).open(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(Instant::now() < deadline, "the program never ran");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn command_opener_without_its_program_fails() {
        let opener = CommandOpener("/nonexistent/synthetic-viewer".to_owned());
        let err = opener.open(Path::new("synthetic.jpg")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
