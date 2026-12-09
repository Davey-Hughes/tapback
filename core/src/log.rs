//! The `--log` file: one line per protocol event and nothing of what the messages say. Method
//! names, request ids, error codes, timings and link states only, so a log can be shared when
//! reporting a problem.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// An append-only protocol log. Clones share one file.
#[derive(Clone)]
pub struct ProtocolLog {
    file: Arc<File>,
}

impl ProtocolLog {
    /// Opens `path` for appending, creating it if needed.
    ///
    /// # Errors
    /// Fails when the file cannot be opened or created.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file: Arc::new(file),
        })
    }

    /// Appends `<ms> <line>`. `<ms>` is wall-clock milliseconds since the Unix epoch, because
    /// the file spans runs. Callers pass no params, results or stderr.
    pub(crate) fn line(&self, line: fmt::Arguments<'_>) {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        // One write per line, so lines from several threads, or two windows sharing the file,
        // do not interleave. A failed write must not end the link, and there is nowhere better
        // to report it.
        let _ = (&*self.file).write_all(format!("{ms} {line}\n").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_stamped_lines_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol.log");
        ProtocolLog::open(&path)
            .unwrap()
            .line(format_args!("link started"));
        let log = ProtocolLog::open(&path).unwrap();
        log.clone().line(format_args!("-> 1 status"));
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<(u128, &str)> = text
            .lines()
            .map(|line| {
                let (ms, rest) = line.split_once(' ').unwrap();
                (ms.parse().unwrap(), rest)
            })
            .collect();
        assert_eq!(
            lines.iter().map(|(_, rest)| *rest).collect::<Vec<_>>(),
            ["link started", "-> 1 status"]
        );
        // Milliseconds since the Unix epoch: anything after 2020 rules out a monotonic clock.
        assert!(lines.iter().all(|(ms, _)| *ms > 1_577_836_800_000));
    }
}
