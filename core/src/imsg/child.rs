//! The child process imsg runs in: locally, or over ssh. The link talks to it only through these
//! traits, so tests can swap in a scripted fake.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// Starts one imsg process; called again for each reconnect.
pub trait Spawner: Send + Sync {
    /// # Errors
    /// Fails when the process cannot be started.
    fn spawn(&self) -> io::Result<ChildIo>;
}

/// The three pipes of a running child and a handle to the process itself.
pub struct ChildIo {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
    pub process: Box<dyn ChildProcess>,
}

pub trait ChildProcess: Send {
    /// Blocks until the process has ended.
    ///
    /// # Errors
    /// Fails when the operating system cannot report the exit.
    fn wait(&mut self) -> io::Result<ExitKind>;

    /// The exit if the process has already ended, without blocking. A reader that sees stdout
    /// close can poll this instead of holding the process lock across `wait`, so `kill` stays
    /// reachable when the pipe closes before the process exits.
    ///
    /// # Errors
    /// Fails when the operating system cannot report the exit.
    fn try_wait(&mut self) -> io::Result<Option<ExitKind>>;

    /// Ends the process; a no-op when it already ended.
    fn kill(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitKind {
    Code(i32),
    /// Ended by a signal, so it has no exit code.
    Signal,
}

/// Runs a program with piped stdio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpawner {
    pub program: String,
    pub args: Vec<String>,
}

struct OsChild(Child);

impl ChildProcess for OsChild {
    fn wait(&mut self) -> io::Result<ExitKind> {
        let status = self.0.wait()?;
        Ok(status.code().map_or(ExitKind::Signal, ExitKind::Code))
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitKind>> {
        Ok(self
            .0
            .try_wait()?
            .map(|status| status.code().map_or(ExitKind::Signal, ExitKind::Code)))
    }

    fn kill(&mut self) {
        // An error means the process already ended, which is the goal.
        let _ = self.0.kill();
    }
}

impl Spawner for CommandSpawner {
    fn spawn(&self) -> io::Result<ChildIo> {
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("child pipes missing"));
        };
        Ok(ChildIo {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
            process: Box::new(OsChild(child)),
        })
    }
}

/// Runs the local imsg as its JSON-RPC server.
#[must_use]
pub fn local_command(imsg: &Path) -> CommandSpawner {
    CommandSpawner {
        program: imsg.to_string_lossy().into_owned(),
        args: vec!["rpc".to_owned()],
    }
}

/// Runs a command on `host` over ssh.
///
/// - `BatchMode` keeps ssh from prompting on a terminal the TUI owns.
/// - `ConnectTimeout` fails a connect to an offline or sleeping host within 10 s; without it the
///   kernel's TCP timeout holds each attempt for a minute or more, far past the reconnect
///   backoff.
/// - The keepalive options end an established link that stops answering within about 45 s; they
///   do nothing for a connect.
/// - `ControlMaster=no` keeps this ssh from becoming a multiplexing master: `close` kills it,
///   which would cut the user's other sessions sharing it, and a master can hold stdout open after
///   imsg exits. A master the user already runs is still used.
/// - `--` stops a host from being read as an option.
#[must_use]
pub fn ssh_command(host: &str, remote: &str) -> CommandSpawner {
    let args = [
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
        host,
        remote,
    ];
    CommandSpawner {
        program: "ssh".to_owned(),
        args: args.map(str::to_owned).to_vec(),
    }
}

/// Quotes for a POSIX shell: ssh hands the remote command to the remote user's shell.
#[must_use]
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[must_use]
pub fn imsg_rpc_remote(imsg_path: &str) -> String {
    format!("{} rpc", sh_quote(imsg_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[cfg(unix)]
    fn shell_cmd(script: &str) -> CommandSpawner {
        CommandSpawner {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
        }
    }

    #[cfg(windows)]
    fn shell_cmd(script: &str) -> CommandSpawner {
        CommandSpawner {
            program: "powershell.exe".to_owned(),
            args: vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                script.to_owned(),
            ],
        }
    }

    fn exit_cmd(code: i32) -> CommandSpawner {
        shell_cmd(&format!("exit {code}"))
    }

    fn wait_stdin_cmd() -> CommandSpawner {
        #[cfg(unix)]
        {
            shell_cmd("read l; exit 0")
        }
        #[cfg(windows)]
        {
            shell_cmd("[void][Console]::In.ReadLine(); exit 0")
        }
    }

    fn sleep_cmd() -> CommandSpawner {
        #[cfg(unix)]
        {
            shell_cmd("sleep 30")
        }
        #[cfg(windows)]
        {
            shell_cmd("Start-Sleep -Seconds 30")
        }
    }

    fn echo_line_cmd() -> CommandSpawner {
        #[cfg(unix)]
        {
            shell_cmd(r#"read l; echo "$l""#)
        }
        #[cfg(windows)]
        {
            shell_cmd(
                "$l = [Console]::In.ReadLine(); [Console]::Write($l + [char]10); [Console]::Out.Flush()",
            )
        }
    }

    #[test]
    fn ssh_argv_is_exact() {
        let spawner = ssh_command("mac", &imsg_rpc_remote("/opt/my imsg/it's"));
        assert_eq!(spawner.program, "ssh");
        assert_eq!(
            spawner.args,
            [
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
                r"'/opt/my imsg/it'\''s' rpc",
            ]
        );
    }

    #[test]
    fn local_command_runs_rpc() {
        let spawner = local_command(Path::new("/usr/local/bin/imsg"));
        assert_eq!(spawner.program, "/usr/local/bin/imsg");
        assert_eq!(spawner.args, ["rpc"]);
    }

    #[test]
    fn command_spawner_reports_exit_codes() {
        for code in [127, 255] {
            let mut io = exit_cmd(code).spawn().unwrap();
            assert_eq!(io.process.wait().unwrap(), ExitKind::Code(code));
        }
    }

    #[test]
    fn command_spawner_try_wait_does_not_block() {
        let mut io = wait_stdin_cmd().spawn().unwrap();
        assert_eq!(io.process.try_wait().unwrap(), None);
        drop(io.stdin);
        let mut exit = None;
        for _ in 0..400 {
            exit = io.process.try_wait().unwrap();
            if exit.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(exit, Some(ExitKind::Code(0)));
    }

    #[test]
    fn command_spawner_reports_signal() {
        let mut io = sleep_cmd().spawn().unwrap();
        io.process.kill();
        let exit = io.process.wait().unwrap();
        #[cfg(unix)]
        assert_eq!(exit, ExitKind::Signal);
        #[cfg(windows)]
        assert!(
            matches!(exit, ExitKind::Code(c) if c != 0),
            "expected non-zero exit after kill, got {exit:?}"
        );
    }

    #[test]
    fn command_spawner_pipes_lines() {
        let mut io = echo_line_cmd().spawn().unwrap();
        io.stdin.write_all(b"hello\n").unwrap();
        io.stdin.flush().unwrap();
        let mut line = String::new();
        BufReader::new(io.stdout).read_line(&mut line).unwrap();
        assert_eq!(line, "hello\n");
        assert_eq!(io.process.wait().unwrap(), ExitKind::Code(0));
    }
}
