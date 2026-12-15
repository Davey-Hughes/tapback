//! The JSON-RPC link to one imsg child. It numbers requests, routes each answer to the tag its
//! request carried, passes notifications on, and reports the child's end exactly once.
//!
//! One reader thread delivers every event, in the order imsg wrote them, and `Ended` last, so a
//! sink that forwards into a channel sees the whole life of the link in order.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::imsg::child::{ChildIo, ChildProcess, ExitKind, Spawner};
use crate::imsg::types::{Notification, RpcError, parse_notification};
use crate::log::ProtocolLog;

/// Requests waiting for an answer at once. Well under imsg's limit of 128, so a stuck link shows
/// up here as `Busy` before imsg starts refusing work.
const MAX_OUTSTANDING: usize = 32;
/// stderr lines kept for the failure message; ssh's diagnostics fit easily.
const STDERR_LINES: usize = 20;
/// The most of one stderr line kept. A progress meter that redraws with `\r` writes one line
/// that never ends, which must not grow without bound.
const STDERR_LINE_BYTES: usize = 1024;
/// How long a child may outlive its stdout before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);
const EXIT_POLL: Duration = Duration::from_millis(20);
/// How long `Ended` waits for stderr to close. Bounded, because an ssh master process can hold
/// the pipe open after the child has exited.
const STDERR_GRACE: Duration = Duration::from_secs(1);
/// How long `close` lets imsg drain the work it accepted once stdin closes.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// How long `close` waits for the stdin writer thread to finish after shutting down the child.
/// Bounded, because a wedged pipe whose peer never closes must not stall quit or reconnect.
const WRITER_GRACE: Duration = Duration::from_millis(200);
/// Largest JSON-RPC line accepted from imsg stdout; anything larger is skipped to bound memory.
const STDOUT_LINE_MAX: usize = 16 * 1024 * 1024;
/// Release the stdout line buffer after an unusually large line rather than keeping it forever.
const STDOUT_BUF_SHRINK: usize = 64 * 1024;
/// JSON-RPC's internal error: stands in for a response from imsg that carries no usable result
/// or error.
const INTERNAL_ERROR: i64 = -32603;

/// What the link delivers to its sink.
// Each event is moved once through the sink and matched, never stored in bulk, so boxing the
// notification would add an allocation per message for nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum LinkEvent<T> {
    /// The answer to the request that carried `tag`.
    Response {
        tag: T,
        result: Result<Value, RpcError>,
    },
    Notification(Notification),
    /// The child is gone. Exactly one, after every other event. `unanswered` holds the tags of
    /// the requests that never got an answer, oldest first.
    Ended {
        exit: LinkExit,
        stderr_tail: Vec<String>,
        unanswered: Vec<T>,
    },
}

/// How the child ended, naming the exit codes that ssh and the remote shell give meaning to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkExit {
    Clean,
    /// ssh itself failed: it could not connect or authenticate, or the connection dropped.
    SshFailed,
    /// The shell found no command at the imsg path.
    ImsgNotFound,
    Code(i32),
    Signal,
}

impl From<ExitKind> for LinkExit {
    fn from(exit: ExitKind) -> Self {
        match exit {
            ExitKind::Code(0) => Self::Clean,
            ExitKind::Code(255) => Self::SshFailed,
            ExitKind::Code(127) => Self::ImsgNotFound,
            ExitKind::Code(code) => Self::Code(code),
            ExitKind::Signal => Self::Signal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    #[error("the link to imsg has ended")]
    Closed,
    #[error("too many requests are waiting for imsg")]
    Busy,
}

// A panic on another thread must not turn every later lock into a second panic.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn note(log: Option<&ProtocolLog>, line: fmt::Arguments<'_>) {
    if let Some(log) = log {
        log.line(line);
    }
}

struct Waiting<T> {
    tag: T,
    sent: Instant,
}

struct Pending<T> {
    next_id: u64,
    // Ordered by id, so `unanswered` lists the oldest request first.
    waiting: BTreeMap<u64, Waiting<T>>,
    // Set when stdout ends: no answer can arrive after that, so new requests are refused.
    closed: bool,
}

struct Shared<T> {
    pending: Mutex<Pending<T>>,
    // Held only for `try_wait` and `kill`, never across a blocking wait, so `close` can always
    // take it and kill.
    process: Mutex<Box<dyn ChildProcess>>,
}

/// A running imsg child and the threads that read it. Dropping it shuts the child down as
/// `close` does.
pub struct Link<T> {
    shared: Arc<Shared<T>>,
    /// Bounded queue feeding the dedicated stdin writer thread so a full child stdin pipe never
    /// blocks request submission or shutdown.
    stdin: Option<SyncSender<(u64, String)>>,
    reader: Option<JoinHandle<()>>,
    // Disconnects when the reader thread returns, so `close` can wait for it with a timeout.
    reader_done: Receiver<()>,
    // Disconnects when the stdin writer thread returns.
    writer_done: Receiver<()>,
    log: Option<ProtocolLog>,
}

impl<T: Send + 'static> Link<T> {
    /// Spawns imsg and starts reading its stdout and stderr. Every event goes to `sink` on the
    /// link's reader thread, so the sink must not wait on the link's owner: `close` waits for
    /// that thread. Forwarding into an unbounded channel is the intended use.
    ///
    /// # Errors
    /// Fails when the child cannot be spawned.
    pub fn start(
        spawner: &dyn Spawner,
        sink: Arc<dyn Fn(LinkEvent<T>) + Send + Sync>,
        log: Option<ProtocolLog>,
    ) -> io::Result<Self> {
        let ChildIo {
            stdin,
            stdout,
            stderr,
            process,
        } = spawner.spawn()?;
        note(log.as_ref(), format_args!("link started"));
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending {
                next_id: 0,
                waiting: BTreeMap::new(),
                closed: false,
            }),
            process: Mutex::new(process),
        });
        let tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_LINES)));
        let (stderr_done_tx, stderr_done) = mpsc::channel();
        thread::spawn({
            let tail = Arc::clone(&tail);
            move || {
                drain_stderr(stderr, &tail);
                drop(stderr_done_tx);
            }
        });
        let (stdin_tx, stdin_rx) = mpsc::sync_channel(MAX_OUTSTANDING);
        let (writer_done_tx, writer_done) = mpsc::channel();
        thread::spawn({
            let log = log.clone();
            move || {
                run_writer(stdin, stdin_rx, log.as_ref());
                drop(writer_done_tx);
            }
        });
        let reader = Reader {
            shared: Arc::clone(&shared),
            sink,
            log: log.clone(),
            tail,
            stderr_done,
        };
        let (reader_done_tx, reader_done) = mpsc::channel();
        let reader = thread::spawn(move || {
            reader.run(stdout);
            drop(reader_done_tx);
        });
        Ok(Self {
            shared,
            stdin: Some(stdin_tx),
            reader: Some(reader),
            reader_done,
            writer_done,
            log,
        })
    }

    /// Sends `method`, with `params` when given; the answer reaches the sink as a `Response`
    /// carrying `tag`. Every request that returns `Ok` is accounted for exactly once: by its
    /// `Response`, or in `Ended`'s `unanswered`.
    ///
    /// A request whose line fails to write still returns `Ok` and stays waiting until `Ended`
    /// lists it: a pipe write can fail part way, so imsg may have read it, and for a send "may
    /// not have sent" is the honest state.
    ///
    /// # Errors
    /// `Closed` once imsg's stdout has ended, before anything is written; `Busy` while 32
    /// requests are waiting for an answer.
    pub fn request(
        &mut self,
        method: &'static str,
        params: Option<Value>,
        tag: T,
    ) -> Result<(), LinkError> {
        let Some(stdin) = self.stdin.as_ref() else {
            return Err(LinkError::Closed);
        };
        let id = {
            let mut pending = lock(&self.shared.pending);
            if pending.closed {
                return Err(LinkError::Closed);
            }
            if pending.waiting.len() >= MAX_OUTSTANDING {
                return Err(LinkError::Busy);
            }
            pending.next_id += 1;
            let id = pending.next_id;
            // Recorded before the line is written, so an answer cannot arrive for an id the
            // reader does not know yet.
            let sent = Instant::now();
            pending.waiting.insert(id, Waiting { tag, sent });
            id
        };
        let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            request["params"] = params;
        }
        note(self.log.as_ref(), format_args!("-> {id} {method}"));
        let mut line = request.to_string();
        line.push('\n');
        if stdin.try_send((id, line)).is_err() {
            // The tag stays waiting: a child that stopped reading is ending, and the reader puts
            // the tag in `Ended`'s `unanswered` when it goes.
            note(self.log.as_ref(), format_args!("-> {id} write failed"));
        }
        Ok(())
    }
}

impl<T> Link<T> {
    /// Closes stdin, which is imsg's clean shutdown, gives it 2 s to drain the work it accepted,
    /// then kills it. Returns once `Ended` has been delivered.
    ///
    /// Assumes that once the child is killed nothing else holds its stdout open, so the reader
    /// reaches EOF and the join returns; a process that kept the pipe would hold `close` until
    /// it let go. For ssh, `ControlMaster=no` in `ssh_command` keeps tapback's ssh from becoming
    /// a master, which can live on past the kill with the pipe.
    pub fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        drop(self.stdin.take());
        if self.reader_done.recv_timeout(CLOSE_GRACE) == Err(RecvTimeoutError::Timeout) {
            lock(&self.shared.process).kill();
        }
        // The reader has finished, or the kill has closed its stdout; joining it is what makes
        // `close` return after `Ended`.
        if reader.join().is_err() {
            // The reader panicked before collecting the child's exit; kill and reap it so it
            // neither keeps running nor stays a zombie.
            lock(&self.shared.process).kill();
            let _ = poll_exit(&self.shared.process, EXIT_GRACE);
        }
        let _ = self.writer_done.recv_timeout(WRITER_GRACE);
    }
}

impl<T> Drop for Link<T> {
    /// Shuts down as `close` does, under the same assumption about stdout.
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The reader thread: routes stdout, then reports the end.
struct Reader<T> {
    shared: Arc<Shared<T>>,
    sink: Arc<dyn Fn(LinkEvent<T>) + Send + Sync>,
    log: Option<ProtocolLog>,
    tail: Arc<Mutex<VecDeque<String>>>,
    // Disconnects when the stderr thread returns.
    stderr_done: Receiver<()>,
}

impl<T> Reader<T> {
    fn run(self, stdout: Box<dyn Read + Send>) {
        self.run_with_limits(stdout, STDOUT_LINE_MAX, STDOUT_BUF_SHRINK);
    }

    fn run_with_limits(
        self,
        stdout: Box<dyn Read + Send>,
        max_line_bytes: usize,
        shrink_above: usize,
    ) {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        // A read error ends the link the same way EOF does.
        loop {
            match read_bounded_line(&mut stdout, &mut line, max_line_bytes) {
                ReadLine::Eof => break,
                ReadLine::Oversized => {
                    note(self.log.as_ref(), format_args!("<- oversized"));
                }
                ReadLine::Line => {
                    if let Some(event) = self.route(&line) {
                        (self.sink)(event);
                    }
                }
            }
            line.clear();
            if line.capacity() > shrink_above {
                line = Vec::new();
            }
        }
        let unanswered = {
            let mut pending = lock(&self.shared.pending);
            pending.closed = true;
            std::mem::take(&mut pending.waiting)
                .into_values()
                .map(|waiting| waiting.tag)
                .collect()
        };
        let exit = LinkExit::from(collect_exit(&self.shared.process));
        // stderr usually closes with the child; the tail must hold all of it when `Ended` goes.
        let _ = self.stderr_done.recv_timeout(STDERR_GRACE);
        let stderr_tail = lock(&self.tail).iter().cloned().collect();
        note(self.log.as_ref(), format_args!("link ended {exit:?}"));
        (self.sink)(LinkEvent::Ended {
            exit,
            stderr_tail,
            unanswered,
        });
    }

    /// An object with an `id` is a response and one without a notification, unless it has both
    /// an `id` and a `method`: that is a request from imsg, and its id names nothing this link
    /// sent, so routing it as a response could hand a pending request a stranger's answer.
    fn route(&self, line: &[u8]) -> Option<LinkEvent<T>> {
        let Ok(Value::Object(message)) = serde_json::from_slice(line) else {
            // The line could hold anything, message text included, so only a marker is logged.
            note(self.log.as_ref(), format_args!("<- malformed"));
            return None;
        };
        match (message.contains_key("id"), message.contains_key("method")) {
            (true, true) => {
                // This client serves no methods. The marker is fixed: nothing vouches that an
                // unexpected line's method holds only a name.
                note(self.log.as_ref(), format_args!("<- request ignored"));
                None
            }
            (true, false) => self.response(message),
            (false, _) => self.notification(message),
        }
    }

    fn response(&self, mut message: Map<String, Value>) -> Option<LinkEvent<T>> {
        let waiting = message.get("id").and_then(Value::as_u64).and_then(|id| {
            let waiting = lock(&self.shared.pending).waiting.remove(&id)?;
            Some((id, waiting))
        });
        // A null id answers a request imsg could not read, and an unknown one answers nothing
        // this link sent: no caller waits on either.
        let Some((id, Waiting { tag, sent })) = waiting else {
            note(self.log.as_ref(), format_args!("<- ? unmatched"));
            return None;
        };
        let error = message.remove("error").filter(|error| !error.is_null());
        let result = match (error, message.remove("result")) {
            (Some(error), _) => Err(serde_json::from_value(error)
                .unwrap_or_else(|_| internal_error("imsg sent an error that does not parse"))),
            (None, Some(result)) => Ok(result),
            // Not `Ok(Null)`: a send would read that as sent.
            (None, None) => Err(internal_error(
                "imsg sent a response with neither a result nor an error",
            )),
        };
        match &result {
            Ok(_) => {
                let ms = sent.elapsed().as_millis();
                note(self.log.as_ref(), format_args!("<- {id} ok {ms}ms"));
            }
            Err(error) => note(
                self.log.as_ref(),
                format_args!("<- {id} err {}", error.code),
            ),
        }
        Some(LinkEvent::Response { tag, result })
    }

    fn notification(&self, mut message: Map<String, Value>) -> Option<LinkEvent<T>> {
        let Some(Value::String(method)) = message.remove("method") else {
            note(self.log.as_ref(), format_args!("<- malformed"));
            return None;
        };
        let params = message.remove("params").unwrap_or(Value::Null);
        let notification = parse_notification(&method, &params);
        // Only allowlisted method names reach the log so an unexpected method string cannot carry
        // untrusted or private content into `--log`.
        let logged = match method.as_str() {
            "message" => "message",
            "watch.overflow" => "watch.overflow",
            _ => "other",
        };
        let unparsed = matches!(method.as_str(), "message" | "watch.overflow")
            && matches!(notification, Notification::Other(_));
        let suffix = if unparsed { " unparsed" } else { "" };
        note(self.log.as_ref(), format_args!("notify {logged}{suffix}"));
        Some(LinkEvent::Notification(notification))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadLine {
    Eof,
    Line,
    Oversized,
}

fn read_bounded_line(reader: &mut impl BufRead, line: &mut Vec<u8>, max_bytes: usize) -> ReadLine {
    line.clear();
    let limit = (max_bytes as u64).saturating_add(1);
    match reader.by_ref().take(limit).read_until(b'\n', line) {
        Ok(0) | Err(_) => ReadLine::Eof,
        Ok(_) if line.len() > max_bytes => {
            if line.last() != Some(&b'\n') && reader.skip_until(b'\n').is_err() {
                return ReadLine::Eof;
            }
            ReadLine::Oversized
        }
        Ok(_) => ReadLine::Line,
    }
}

fn run_writer(
    mut stdin: Box<dyn Write + Send>,
    rx: Receiver<(u64, String)>,
    log: Option<&ProtocolLog>,
) {
    for (id, line) in rx {
        if stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .is_err()
        {
            note(log, format_args!("-> {id} write failed"));
            return;
        }
    }
}

fn internal_error(message: &str) -> RpcError {
    RpcError {
        code: INTERNAL_ERROR,
        message: message.to_owned(),
        data: None,
    }
}

/// The child's exit once its stdout has closed. Polls rather than waits, so the process lock is
/// never held across a block and `close` can still kill.
fn collect_exit(process: &Mutex<Box<dyn ChildProcess>>) -> ExitKind {
    if let Some(exit) = poll_exit(process, EXIT_GRACE) {
        return exit;
    }
    // With stdout gone the child can answer nothing, so one that lingers is ended.
    lock(process).kill();
    // A killed child ends at once; the bound covers an OS that never reports it.
    poll_exit(process, EXIT_GRACE).unwrap_or(ExitKind::Signal)
}

fn poll_exit(process: &Mutex<Box<dyn ChildProcess>>, within: Duration) -> Option<ExitKind> {
    let deadline = Instant::now() + within;
    loop {
        // Its own statement, so the guard drops before the sleep.
        let exit = lock(process).try_wait();
        match exit {
            Ok(Some(exit)) => return Some(exit),
            Ok(None) if Instant::now() < deadline => thread::sleep(EXIT_POLL),
            // An OS that cannot report the exit now will not report it later.
            Ok(None) | Err(_) => return None,
        }
    }
}

/// Keeps the last `STDERR_LINES` lines of stderr until it closes, each cut to
/// `STDERR_LINE_BYTES`. Decoded lossily, since a diagnostic in another encoding is still worth
/// showing.
fn drain_stderr(stderr: Box<dyn Read + Send>, tail: &Mutex<VecDeque<String>>) {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    while matches!(
        stderr.by_ref().take(STDERR_LINE_BYTES as u64).read_until(b'\n', &mut line),
        Ok(n) if n > 0
    ) {
        if line.len() == STDERR_LINE_BYTES && line.last() != Some(&b'\n') {
            // A read error here ends the loop at the next read, as it would anyway.
            let _ = stderr.skip_until(b'\n');
            // The cut can split a character; dropping its first bytes keeps them from showing as
            // a replacement character.
            if let Err(e) = std::str::from_utf8(&line)
                && e.error_len().is_none()
            {
                line.truncate(e.valid_up_to());
            }
        }
        let text = String::from_utf8_lossy(&line)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        let mut tail = lock(tail);
        if tail.len() == STDERR_LINES {
            tail.pop_front();
        }
        tail.push_back(text);
        drop(tail);
        line.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imsg::child::CommandSpawner;
    use crate::test_support::{FakeImsg, fixture};

    // Generous: a loaded machine can be slow to schedule the fake's threads, and the exit and
    // close graces are 2 s.
    const WAIT: Duration = Duration::from_secs(10);

    type Events = Receiver<LinkEvent<u32>>;

    fn start_with(spawner: &dyn Spawner, log: Option<ProtocolLog>) -> (Link<u32>, Events) {
        let (tx, rx) = mpsc::channel();
        let sink = Arc::new(move |event: LinkEvent<u32>| {
            let _ = tx.send(event);
        });
        (Link::start(spawner, sink, log).unwrap(), rx)
    }

    fn start(fake: &FakeImsg) -> (Link<u32>, Events) {
        start_with(fake, None)
    }

    fn next(events: &Events) -> LinkEvent<u32> {
        events.recv_timeout(WAIT).expect("no event in time")
    }

    /// Closes the link and returns the events that arrived since the last `next`. `close`
    /// returns only after `Ended`, so this is everything the link will ever deliver.
    fn close(link: Link<u32>, events: &Events) -> Vec<LinkEvent<u32>> {
        link.close();
        events.try_iter().collect()
    }

    fn ended(exit: LinkExit, unanswered: Vec<u32>) -> LinkEvent<u32> {
        LinkEvent::Ended {
            exit,
            stderr_tail: Vec::new(),
            unanswered,
        }
    }

    /// The fake with part of its child swapped, for what it cannot script: bytes that are not
    /// JSON, a stdout that closes before the process ends, a process that outlives its stdin.
    struct Altered<F> {
        fake: FakeImsg,
        alter: F,
    }

    impl<F: Fn(&mut ChildIo) + Send + Sync> Spawner for Altered<F> {
        fn spawn(&self) -> io::Result<ChildIo> {
            let mut io = self.fake.spawn()?;
            (self.alter)(&mut io);
            Ok(io)
        }
    }

    fn prefix_stdout(io: &mut ChildIo, bytes: &'static [u8]) {
        let rest = std::mem::replace(&mut io.stdout, Box::new(io::empty()));
        io.stdout = Box::new(bytes.chain(rest));
    }

    #[test]
    fn routes_out_of_order_responses() {
        let status = fixture("status-ready.json");
        let chats = fixture("chats.json");
        let fake = FakeImsg::new()
            .reply("status", status.clone())
            .reply("chats.list", chats.clone())
            .delay("status", Duration::from_millis(100));
        let (mut link, events) = start(&fake);
        link.request("status", None, 1).unwrap();
        link.request("chats.list", Some(json!({"limit": 100})), 2)
            .unwrap();
        let mut answers = vec![next(&events), next(&events)];
        // The arrival order is the fake's timing; routing must not depend on it.
        answers.sort_by_key(|event| match event {
            LinkEvent::Response { tag, .. } => *tag,
            _ => u32::MAX,
        });
        assert_eq!(
            answers,
            [
                LinkEvent::Response {
                    tag: 1,
                    result: Ok(status)
                },
                LinkEvent::Response {
                    tag: 2,
                    result: Ok(chats)
                },
            ]
        );
        assert_eq!(close(link, &events), [ended(LinkExit::Clean, vec![])]);
    }

    #[test]
    fn requests_carry_rising_ids_and_omit_absent_params() {
        let fake = FakeImsg::new()
            .reply("status", json!({}))
            .reply("chats.list", json!({}));
        let (mut link, events) = start(&fake);
        link.request("status", None, 1).unwrap();
        link.request("chats.list", Some(json!({"limit": 100})), 2)
            .unwrap();
        next(&events);
        next(&events);
        assert_eq!(
            fake.requests(),
            [
                json!({"jsonrpc": "2.0", "id": 1, "method": "status"}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "chats.list", "params": {"limit": 100}}),
            ]
        );
        close(link, &events);
    }

    #[test]
    fn forwards_notifications() {
        let fake = FakeImsg::new()
            .reply("watch.subscribe", json!({"subscription": 1}))
            .notify_after("watch.subscribe", fixture("notify-new.json"));
        let (mut link, events) = start(&fake);
        let params = json!({"attachments": true, "include_reactions": true});
        link.request("watch.subscribe", Some(params), 1).unwrap();
        assert_eq!(
            next(&events),
            LinkEvent::Response {
                tag: 1,
                result: Ok(json!({"subscription": 1}))
            }
        );
        let LinkEvent::Notification(Notification::Message(message)) = next(&events) else {
            panic!("not a message notification");
        };
        assert_eq!(message.id, 301);
        close(link, &events);
    }

    #[test]
    fn error_responses_carry_the_rpc_error() {
        let fake = FakeImsg::new().error_once("chats.get", fixture("error-maybe-sent.json"));
        let (mut link, events) = start(&fake);
        link.request("chats.get", Some(json!({"chat_id": 1})), 4)
            .unwrap();
        let LinkEvent::Response {
            tag: 4,
            result: Err(error),
        } = next(&events)
        else {
            panic!("not an error response for tag 4");
        };
        assert_eq!(error.code, -32001);
        assert_eq!(error.retry_safe(), Some(false));
        close(link, &events);
    }

    #[test]
    fn ended_carries_unanswered_tags() {
        let fake = FakeImsg::new()
            .reply("send", json!({"ok": true}))
            .delay("send", Duration::from_secs(1))
            .exit_after(1, 255);
        let (mut link, events) = start(&fake);
        let params = json!({"chat_guid": "CHAT-0001", "text": "Synthetic"});
        link.request("send", Some(params), 7).unwrap();
        assert_eq!(next(&events), ended(LinkExit::SshFailed, vec![7]));
        assert_eq!(link.request("status", None, 8), Err(LinkError::Closed));
        assert_eq!(close(link, &events), []);
    }

    /// A stdin whose every write fails, as a pipe does once its reader has gone.
    struct BrokenPipe;

    impl Write for BrokenPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn failed_write_leaves_the_request_unanswered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol.log");
        // The fake's real stdin is held, so the fake lives until the test lets it go.
        let held = Arc::new(Mutex::new(Vec::new()));
        let spawner = Altered {
            fake: FakeImsg::new(),
            alter: {
                let held = Arc::clone(&held);
                move |io: &mut ChildIo| {
                    let stdin = std::mem::replace(&mut io.stdin, Box::new(BrokenPipe));
                    lock(&held).push(stdin);
                }
            },
        };
        let log = ProtocolLog::open(&path).unwrap();
        let (mut link, events) = start_with(&spawner, Some(log));
        let params = json!({"chat_guid": "CHAT-0001", "text": "SYNTHETIC-SECRET"});
        assert_eq!(link.request("send", Some(params), 7), Ok(()));
        lock(&held).clear();
        assert_eq!(next(&events), ended(LinkExit::Clean, vec![7]));
        assert_eq!(link.request("status", None, 8), Err(LinkError::Closed));
        assert_eq!(close(link, &events), []);

        let text = std::fs::read_to_string(&path).unwrap();
        for expected in [" -> 1 send", " -> 1 write failed"] {
            assert!(text.contains(expected), "{expected:?} missing:\n{text}");
        }
        for secret in ["SYNTHETIC-SECRET", "CHAT-0001", "chat_guid"] {
            assert!(!text.contains(secret), "{secret} reached the log:\n{text}");
        }
    }

    #[test]
    fn busy_past_32_outstanding() {
        let fake = FakeImsg::new()
            .reply("status", json!({}))
            .delay("status", Duration::from_secs(60));
        let (mut link, events) = start(&fake);
        for tag in 0..32 {
            link.request("status", None, tag).unwrap();
        }
        assert_eq!(link.request("status", None, 32), Err(LinkError::Busy));
        assert_eq!(
            close(link, &events),
            [ended(LinkExit::Clean, (0..32).collect())]
        );
    }

    #[test]
    fn malformed_line_is_skipped() {
        let spawner = Altered {
            fake: FakeImsg::new().reply("status", json!({})),
            alter: |io: &mut ChildIo| {
                prefix_stdout(
                    io,
                    concat!(
                        "not json\n",
                        "[1]\n",
                        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#,
                        "\n",
                        r#"{"jsonrpc":"2.0","id":99,"result":{}}"#,
                        "\n",
                    )
                    .as_bytes(),
                );
            },
        };
        let (mut link, events) = start_with(&spawner, None);
        link.request("status", None, 1).unwrap();
        assert_eq!(
            next(&events),
            LinkEvent::Response {
                tag: 1,
                result: Ok(json!({}))
            }
        );
        assert_eq!(close(link, &events), [ended(LinkExit::Clean, vec![])]);
    }

    /// A fake whose answer to `chats.list` is followed by `line` while `send`, id 1, still
    /// waits, so the line reaches the reader only once id 1 is pending.
    fn after_send_is_pending(line: Value) -> FakeImsg {
        FakeImsg::new()
            .reply("send", json!({"ok": true}))
            .delay("send", Duration::from_secs(60))
            .reply("chats.list", json!({}))
            .notify_after("chats.list", line)
    }

    fn send_then_list(link: &mut Link<u32>) {
        let params = json!({"chat_guid": "CHAT-0001", "text": "Synthetic"});
        link.request("send", Some(params), 1).unwrap();
        link.request("chats.list", Some(json!({"limit": 100})), 2)
            .unwrap();
    }

    #[test]
    fn response_without_result_or_error_is_an_internal_error() {
        let fake = after_send_is_pending(json!({"jsonrpc": "2.0", "id": 1}));
        let (mut link, events) = start(&fake);
        send_then_list(&mut link);
        assert_eq!(
            next(&events),
            LinkEvent::Response {
                tag: 2,
                result: Ok(json!({}))
            }
        );
        let LinkEvent::Response {
            tag: 1,
            result: Err(error),
        } = next(&events)
        else {
            panic!("not an error response for tag 1");
        };
        assert_eq!(error.code, -32603);
        assert_eq!(close(link, &events), [ended(LinkExit::Clean, vec![])]);
    }

    #[test]
    fn explicit_null_result_is_ok() {
        let fake = FakeImsg::new().reply("status", Value::Null);
        let (mut link, events) = start(&fake);
        link.request("status", None, 1).unwrap();
        assert_eq!(
            next(&events),
            LinkEvent::Response {
                tag: 1,
                result: Ok(Value::Null)
            }
        );
        close(link, &events);
    }

    #[test]
    fn request_from_imsg_is_not_a_response() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol.log");
        let request =
            json!({"jsonrpc": "2.0", "id": 1, "method": "SYNTHETIC-METHOD", "params": {}});
        let log = ProtocolLog::open(&path).unwrap();
        let (mut link, events) = start_with(&after_send_is_pending(request), Some(log));
        send_then_list(&mut link);
        assert_eq!(
            next(&events),
            LinkEvent::Response {
                tag: 2,
                result: Ok(json!({}))
            }
        );
        // Taken for a response, the request would have answered the pending send.
        assert_eq!(close(link, &events), [ended(LinkExit::Clean, vec![1])]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(" <- request ignored"), "{text}");
        assert!(!text.contains("SYNTHETIC-METHOD"), "{text}");
    }

    #[test]
    fn ends_when_stdout_closes_but_the_child_lingers() {
        let spawner = Altered {
            fake: FakeImsg::new(),
            alter: |io: &mut ChildIo| io.stdout = Box::new(io::empty()),
        };
        let (link, events) = start_with(&spawner, None);
        assert_eq!(next(&events), ended(LinkExit::Signal, vec![]));
        assert_eq!(close(link, &events), []);
    }

    #[test]
    fn close_kills_a_child_that_outlives_stdin() {
        let held = Arc::new(Mutex::new(Vec::new()));
        let spawner = Altered {
            fake: FakeImsg::new(),
            alter: {
                let held = Arc::clone(&held);
                move |io: &mut ChildIo| {
                    let stdin = std::mem::replace(&mut io.stdin, Box::new(io::sink()));
                    lock(&held).push(stdin);
                }
            },
        };
        let (link, events) = start_with(&spawner, None);
        assert_eq!(close(link, &events), [ended(LinkExit::Signal, vec![])]);
    }

    #[test]
    fn dropping_the_link_ends_the_child() {
        let (link, events) = start(&FakeImsg::new());
        drop(link);
        let rest: Vec<_> = events.try_iter().collect();
        assert_eq!(rest, [ended(LinkExit::Clean, vec![])]);
    }

    #[test]
    fn stderr_tail_keeps_the_last_20_lines() {
        let fake = (0..25).fold(FakeImsg::new(), |fake, i| fake.stderr(&format!("line {i}")));
        let (link, events) = start(&fake);
        assert_eq!(
            close(link, &events),
            [LinkEvent::Ended {
                exit: LinkExit::Clean,
                stderr_tail: (5..25).map(|i| format!("line {i}")).collect(),
                unanswered: vec![],
            }]
        );
    }

    #[test]
    fn stderr_tail_cuts_long_lines() {
        // One byte, then two-byte characters: the cut at 1024 bytes falls inside one. The lines
        // together fit in one 4 KiB page, since the fake writes stderr before anything reads it
        // and a pipe can be that small when the user has many open.
        let long = format!("a{}", "é".repeat(1000));
        let progress = "\rsynthetic 1%".repeat(100);
        let fake = FakeImsg::new()
            .stderr(&long)
            .stderr(&progress)
            .stderr("after");
        let (link, events) = start(&fake);
        let [LinkEvent::Ended { stderr_tail, .. }] = &close(link, &events)[..] else {
            panic!("no Ended");
        };
        let cut = format!("a{}", "é".repeat(511));
        assert_eq!(cut.len(), 1023);
        assert_eq!(stderr_tail[0], cut);
        assert_eq!(stderr_tail[1], progress[..1024]);
        assert_eq!(stderr_tail[2], "after");
        assert_eq!(stderr_tail.len(), 3);
    }

    #[test]
    fn runs_over_a_real_child_process() {
        // Child shell stands in for ssh over real pipes: it answers the link's first request, id
        // 1, then exits as ssh does when the connection drops.
        #[cfg(unix)]
        let spawner = CommandSpawner {
            program: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                r#"read l; echo '{"jsonrpc":"2.0","id":1,"result":{"ok":true}}'; exit 255"#
                    .to_owned(),
            ],
        };
        #[cfg(windows)]
        let spawner = CommandSpawner {
            program: "powershell.exe".to_owned(),
            args: vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "[void][Console]::In.ReadLine(); [Console]::Write(('{~jsonrpc~:~2.0~,~id~:1,~result~:{~ok~:true}}' -replace '~',[char]34) + [char]10); [Console]::Out.Flush(); exit 255".to_owned(),
            ],
        };
        let (mut link, events) = start_with(&spawner, None);
        link.request("status", None, 1).unwrap();
        assert_eq!(
            next(&events),
            LinkEvent::Response {
                tag: 1,
                result: Ok(json!({"ok": true}))
            }
        );
        assert_eq!(next(&events), ended(LinkExit::SshFailed, vec![]));
        assert_eq!(close(link, &events), []);
    }

    #[test]
    fn exit_codes_name_their_cause() {
        let exits = [
            ExitKind::Code(0),
            ExitKind::Code(255),
            ExitKind::Code(127),
            ExitKind::Code(3),
            ExitKind::Signal,
        ]
        .map(LinkExit::from);
        assert_eq!(
            exits,
            [
                LinkExit::Clean,
                LinkExit::SshFailed,
                LinkExit::ImsgNotFound,
                LinkExit::Code(3),
                LinkExit::Signal,
            ]
        );
    }

    #[test]
    fn log_has_no_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol.log");
        let history = json!({"messages": [{
            "id": 1,
            "chat_id": 1,
            "guid": "MSG-0001",
            "text": "SYNTHETIC-SECRET",
            "created_at": "2026-12-09T12:00:00.000Z",
        }]});
        let spawner = Altered {
            fake: FakeImsg::new()
                .reply("messages.history", history)
                .notify_after("messages.history", fixture("notify-new.json"))
                .error_once(
                    "chats.list",
                    json!({"code": -32602, "message": "SYNTHETIC-SECRET is not a key"}),
                )
                .stderr("+15555550100"),
            alter: |io: &mut ChildIo| prefix_stdout(io, b"SYNTHETIC-SECRET\n"),
        };
        let log = ProtocolLog::open(&path).unwrap();
        let (mut link, events) = start_with(&spawner, Some(log));
        let params = json!({"chat_id": 1, "limit": 50, "attachments": false});
        link.request("messages.history", Some(params), 1).unwrap();
        link.request("chats.list", Some(json!({"limit": 100})), 2)
            .unwrap();
        // The history answer, the notification after it, the chats.list error.
        for _ in 0..3 {
            next(&events);
        }
        // The secrets reached the link; they must still stay out of the log.
        let [LinkEvent::Ended { stderr_tail, .. }] = &close(link, &events)[..] else {
            panic!("no Ended");
        };
        assert_eq!(stderr_tail, &["+15555550100"]);

        let text = std::fs::read_to_string(&path).unwrap();
        for secret in [
            "SYNTHETIC-SECRET",
            "+15555550100",
            "Running late",
            "chat_id",
        ] {
            assert!(!text.contains(secret), "{secret} reached the log:\n{text}");
        }
        for line in text.lines() {
            let (ms, _) = line.split_once(' ').unwrap();
            assert!(ms.parse::<u128>().is_ok(), "no timestamp: {line}");
        }
        for expected in [
            " link started",
            " -> 1 messages.history",
            " <- 1 ok ",
            " notify message",
            " -> 2 chats.list",
            " <- 2 err -32602",
            " <- malformed",
            " link ended Clean",
        ] {
            assert!(text.contains(expected), "{expected:?} missing:\n{text}");
        }
    }

    #[test]
    fn log_marks_a_notification_that_did_not_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol.log");
        let bad =
            json!({"jsonrpc": "2.0", "method": "message", "params": {"message": {"id": "x"}}});
        let fake = FakeImsg::new()
            .reply("chats.list", json!({}))
            .notify_after("chats.list", bad)
            .notify_after("chats.list", fixture("notify-new.json"));
        let log = ProtocolLog::open(&path).unwrap();
        let (mut link, events) = start_with(&fake, Some(log));
        link.request("chats.list", Some(json!({"limit": 100})), 1)
            .unwrap();
        for _ in 0..3 {
            next(&events);
        }
        close(link, &events);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(" notify message unparsed\n"), "{text}");
        assert!(text.contains(" notify message\n"), "{text}");
    }

    #[test]
    fn log_allowlists_notification_methods() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol.log");
        let unknown = json!({
            "jsonrpc": "2.0",
            "method": "SYNTHETIC-SECRET-METHOD",
            "params": {"body": "SYNTHETIC-SECRET-BODY"},
        });
        let fake = FakeImsg::new()
            .reply("chats.list", json!({}))
            .notify_after("chats.list", fixture("notify-overflow.json"))
            .notify_after("chats.list", unknown);
        let log = ProtocolLog::open(&path).unwrap();
        let (mut link, events) = start_with(&fake, Some(log));
        link.request("chats.list", Some(json!({"limit": 100})), 1)
            .unwrap();
        for _ in 0..3 {
            next(&events);
        }
        close(link, &events);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(" notify watch.overflow\n"), "{text}");
        assert!(text.contains(" notify other\n"), "{text}");
        assert!(!text.contains("SYNTHETIC-SECRET"), "{text}");
    }

    /// A stdin that blocks inside `write` until `release` drops, simulating a wedged full pipe.
    struct BlockedStdin {
        release: Receiver<()>,
    }

    impl Write for BlockedStdin {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _ = self.release.recv();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn wedged_stdin_does_not_stall_request_or_close() {
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(Some(release_rx));
        let held = Arc::new(Mutex::new(Vec::new()));
        let spawner = Altered {
            fake: FakeImsg::new(),
            alter: {
                let held = Arc::clone(&held);
                move |io: &mut ChildIo| {
                    let rx = lock(&release_rx).take().expect("spawned once");
                    let real =
                        std::mem::replace(&mut io.stdin, Box::new(BlockedStdin { release: rx }));
                    lock(&held).push(real);
                }
            },
        };
        let (mut link, events) = start_with(&spawner, None);
        let started = Instant::now();
        link.request("status", None, 1).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "request blocked on wedged stdin"
        );
        let ended_events = close(link, &events);
        assert_eq!(ended_events, [ended(LinkExit::Signal, vec![1])]);
        drop(release_tx);
    }

    #[test]
    fn read_bounded_line_skips_oversized_and_reader_shrinks_buffer() {
        struct InstantExit;
        impl ChildProcess for InstantExit {
            fn wait(&mut self) -> io::Result<ExitKind> {
                Ok(ExitKind::Code(0))
            }
            fn try_wait(&mut self) -> io::Result<Option<ExitKind>> {
                Ok(Some(ExitKind::Code(0)))
            }
            fn kill(&mut self) {}
        }

        let mut cursor = io::Cursor::new(b"0123456789abcdef\nok\n".as_slice());
        let mut buf = Vec::new();
        assert_eq!(
            read_bounded_line(&mut cursor, &mut buf, 8),
            ReadLine::Oversized
        );
        assert_eq!(read_bounded_line(&mut cursor, &mut buf, 8), ReadLine::Line);
        assert_eq!(buf, b"ok\n");
        assert_eq!(read_bounded_line(&mut cursor, &mut buf, 8), ReadLine::Eof);

        // End-to-end Reader with a tight limit: skips an oversized line, logs a fixed marker
        // without leaking its content, and still routes the next valid line.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol.log");
        let log = ProtocolLog::open(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        let (stderr_done_tx, stderr_done) = mpsc::channel();
        drop(stderr_done_tx);
        let shared = Arc::new(Shared::<u32> {
            pending: Mutex::new(Pending {
                next_id: 1,
                waiting: BTreeMap::from([(
                    1,
                    Waiting {
                        tag: 1,
                        sent: Instant::now(),
                    },
                )]),
                closed: false,
            }),
            process: Mutex::new(Box::new(InstantExit)),
        });
        let reader = Reader {
            shared,
            sink: Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
            log: Some(log),
            tail: Arc::new(Mutex::new(VecDeque::new())),
            stderr_done,
        };
        let stream = format!(
            "{{\"jsonrpc\":\"2.0\",\"secret\":\"SYNTHETIC-SECRET-{}\"}}\n{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{}}}}\n",
            "x".repeat(128)
        );
        reader.run_with_limits(Box::new(io::Cursor::new(stream.into_bytes())), 64, 32);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            events,
            [
                LinkEvent::Response {
                    tag: 1,
                    result: Ok(json!({})),
                },
                ended(LinkExit::Clean, vec![]),
            ]
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(" <- oversized\n"), "{text}");
        assert!(!text.contains("SYNTHETIC-SECRET"), "{text}");
    }

    #[test]
    fn shutdown_kills_and_reaps_child_when_reader_panics() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordingChild {
            killed: Arc<AtomicBool>,
            reaped: Arc<AtomicBool>,
        }
        impl ChildProcess for RecordingChild {
            fn wait(&mut self) -> io::Result<ExitKind> {
                self.reaped.store(true, Ordering::SeqCst);
                Ok(ExitKind::Signal)
            }
            fn try_wait(&mut self) -> io::Result<Option<ExitKind>> {
                if self.killed.load(Ordering::SeqCst) {
                    self.reaped.store(true, Ordering::SeqCst);
                    Ok(Some(ExitKind::Signal))
                } else {
                    Ok(None)
                }
            }
            fn kill(&mut self) {
                self.killed.store(true, Ordering::SeqCst);
            }
        }

        let killed = Arc::new(AtomicBool::new(false));
        let reaped = Arc::new(AtomicBool::new(false));
        let spawner = Altered {
            fake: FakeImsg::new().reply("status", json!({})),
            alter: {
                let killed = Arc::clone(&killed);
                let reaped = Arc::clone(&reaped);
                move |io: &mut ChildIo| {
                    io.process = Box::new(RecordingChild {
                        killed: Arc::clone(&killed),
                        reaped: Arc::clone(&reaped),
                    });
                }
            },
        };
        let sink: Arc<dyn Fn(LinkEvent<u32>) + Send + Sync> = Arc::new(|_| {
            panic!("synthetic sink panic");
        });
        let mut link = Link::start(&spawner, sink, None).unwrap();
        link.request("status", None, 1).unwrap();
        link.close();
        assert!(killed.load(Ordering::SeqCst), "child was not killed");
        assert!(reaped.load(Ordering::SeqCst), "child was not reaped");
    }
}
