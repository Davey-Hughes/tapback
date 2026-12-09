//! A scripted imsg for tests: it answers JSON-RPC requests over in-process pipes, so no test
//! spawns ssh or a real imsg or can send a message.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, PipeReader, PipeWriter, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::imsg::child::{ChildIo, ChildProcess, ExitKind, Spawner};

/// Reads a fixture from core/tests/fixtures.
///
/// # Panics
/// Panics when the file is missing or is not JSON.
#[must_use]
pub fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("fixture {name}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
}

// A panicking test thread must not turn every later lock into a second panic.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Outcome {
    Result(Value),
    Error(Value),
}

#[derive(Default)]
struct Script {
    replies: HashMap<String, Value>,
    once: HashMap<String, VecDeque<Outcome>>,
    delays: HashMap<String, Duration>,
    notify: HashMap<String, Vec<Value>>,
    exit_after: Option<(usize, i32)>,
    stderr: Vec<String>,
}

#[derive(Default)]
struct State {
    script: Script,
    requests: Vec<Value>,
    /// Every spawn, oldest first.
    spawned: Vec<Arc<Spawn>>,
}

/// What one request gets, decided under the state lock and carried out after it is released.
struct Plan {
    messages: Vec<Value>,
    delay: Duration,
    exit: Option<i32>,
}

impl State {
    fn plan(&mut self, request: &Value, own_count: usize) -> Plan {
        self.requests.push(request.clone());
        let method = request["method"].as_str().unwrap_or_default();
        let outcome = self
            .script
            .once
            .get_mut(method)
            .and_then(VecDeque::pop_front)
            .or_else(|| {
                self.script
                    .replies
                    .get(method)
                    .map(|v| Outcome::Result(v.clone()))
            });
        let id = &request["id"];
        let mut messages = vec![match outcome {
            Some(Outcome::Result(result)) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Some(Outcome::Error(error)) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
            None => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found"},
            }),
        }];
        messages.extend(self.script.notify.remove(method).unwrap_or_default());
        let exit = match self.script.exit_after {
            Some((n, code)) if own_count >= n => {
                self.script.exit_after = None;
                Some(code)
            }
            _ => None,
        };
        Plan {
            messages,
            delay: self.script.delays.get(method).copied().unwrap_or_default(),
            exit,
        }
    }
}

/// One spawn's output side. Closing sets both writers to None so the client's readers see EOF and
/// a delayed reply that fires afterwards writes nothing.
struct Spawn {
    stdout: Mutex<Option<PipeWriter>>,
    stderr: Mutex<Option<PipeWriter>>,
    exit: Mutex<Option<ExitKind>>,
    exited: Condvar,
}

impl Spawn {
    fn send(&self, message: &Value) {
        if let Some(out) = lock(&self.stdout).as_mut() {
            // The client may have dropped its end already; there is nobody left to tell.
            let _ = writeln!(out, "{message}").and_then(|()| out.flush());
        }
    }

    fn is_open(&self) -> bool {
        lock(&self.stdout).is_some()
    }

    fn close(&self, kind: ExitKind) {
        // The exit is recorded before the pipes close: the link polls `try_wait` as soon as it
        // sees stdout end, and must find the exit already there.
        lock(&self.exit).get_or_insert(kind);
        self.exited.notify_all();
        lock(&self.stdout).take();
        lock(&self.stderr).take();
    }

    fn deliver(self: &Arc<Self>, messages: Vec<Value>, delay: Duration) {
        let send_all = {
            let spawn = Arc::clone(self);
            move || messages.iter().for_each(|m| spawn.send(m))
        };
        if delay.is_zero() {
            send_all();
        } else {
            // A timer thread keeps a delayed reply from holding up later requests.
            thread::spawn(move || {
                thread::sleep(delay);
                send_all();
            });
        }
    }
}

fn serve(state: &Arc<Mutex<State>>, spawn: &Arc<Spawn>, stdin: PipeReader) {
    let mut own_count = 0;
    for line in BufReader::new(stdin).lines() {
        let Ok(line) = line else { break };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        own_count += 1;
        let plan = lock(state).plan(&request, own_count);
        if let Some(code) = plan.exit {
            // Pending delayed replies are dropped by the close; an undelayed one still goes out.
            if plan.delay.is_zero() {
                plan.messages.iter().for_each(|m| spawn.send(m));
            }
            spawn.close(ExitKind::Code(code));
            return;
        }
        spawn.deliver(plan.messages, plan.delay);
    }
    spawn.close(ExitKind::Code(0));
}

struct FakeProcess(Arc<Spawn>);

impl ChildProcess for FakeProcess {
    fn wait(&mut self) -> io::Result<ExitKind> {
        let mut exit = lock(&self.0.exit);
        loop {
            if let Some(kind) = *exit {
                return Ok(kind);
            }
            exit = self
                .0
                .exited
                .wait(exit)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitKind>> {
        Ok(*lock(&self.0.exit))
    }

    fn kill(&mut self) {
        self.0.close(ExitKind::Signal);
    }
}

/// A scripted imsg. Clones share one script, request log and spawn count, so a test keeps a
/// handle while a session owns another.
#[derive(Clone, Default)]
pub struct FakeImsg {
    state: Arc<Mutex<State>>,
}

impl FakeImsg {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn script(self, f: impl FnOnce(&mut Script)) -> Self {
        f(&mut lock(&self.state).script);
        self
    }

    /// Answers every call of `method` with `result` once the one-shot replies are used up.
    #[must_use]
    pub fn reply(self, method: &str, result: Value) -> Self {
        self.script(|s| {
            s.replies.insert(method.to_owned(), result);
        })
    }

    /// Answers the next call of `method`, across spawns, then falls back to `reply`.
    #[must_use]
    pub fn reply_once(self, method: &str, result: Value) -> Self {
        self.script(|s| {
            s.once
                .entry(method.to_owned())
                .or_default()
                .push_back(Outcome::Result(result));
        })
    }

    #[must_use]
    pub fn error_once(self, method: &str, error: Value) -> Self {
        self.script(|s| {
            s.once
                .entry(method.to_owned())
                .or_default()
                .push_back(Outcome::Error(error));
        })
    }

    /// Holds every reply of `method` back by `by`.
    #[must_use]
    pub fn delay(self, method: &str, by: Duration) -> Self {
        self.script(|s| {
            s.delays.insert(method.to_owned(), by);
        })
    }

    /// Sends `notification` once, right after the reply to `method`.
    #[must_use]
    pub fn notify_after(self, method: &str, notification: Value) -> Self {
        self.script(|s| {
            s.notify
                .entry(method.to_owned())
                .or_default()
                .push(notification);
        })
    }

    /// On the first spawn that receives `requests` requests, answers the last one, then ends
    /// with `code`. Later spawns run normally.
    #[must_use]
    pub fn exit_after(self, requests: usize, code: i32) -> Self {
        self.script(|s| s.exit_after = Some((requests, code)))
    }

    /// Writes `line` to the stderr of every spawn as it starts.
    #[must_use]
    pub fn stderr(self, line: &str) -> Self {
        self.script(|s| s.stderr.push(line.to_owned()))
    }

    /// Every request received, across spawns.
    #[must_use]
    pub fn requests(&self) -> Vec<Value> {
        lock(&self.state).requests.clone()
    }

    /// How each spawn ended, oldest first: `Code(0)` when it read the end of its stdin, the code
    /// `exit_after` gave when it ended on cue, `Signal` when it was killed, `None` while it runs.
    #[must_use]
    pub fn exits(&self) -> Vec<Option<ExitKind>> {
        // Copied out first, so the state lock is never held while a spawn's lock is taken.
        let spawned = lock(&self.state).spawned.clone();
        spawned.iter().map(|spawn| *lock(&spawn.exit)).collect()
    }

    #[must_use]
    pub fn spawns(&self) -> usize {
        lock(&self.state).spawned.len()
    }

    /// Emits `notification` on the newest spawn.
    ///
    /// # Panics
    /// Panics when no spawn is live: a test that pushes into nothing has a bug.
    pub fn push(&self, notification: &Value) {
        let spawn = lock(&self.state).spawned.last().cloned();
        let spawn = spawn.filter(|s| s.is_open()).expect("push: no live spawn");
        spawn.send(notification);
    }
}

impl Spawner for FakeImsg {
    fn spawn(&self) -> io::Result<ChildIo> {
        let (stdin_r, stdin_w) = io::pipe()?;
        let (stdout_r, stdout_w) = io::pipe()?;
        let (stderr_r, mut stderr_w) = io::pipe()?;
        let lines = lock(&self.state).script.stderr.clone();
        for line in lines {
            writeln!(stderr_w, "{line}")?;
        }
        let spawn = Arc::new(Spawn {
            stdout: Mutex::new(Some(stdout_w)),
            stderr: Mutex::new(Some(stderr_w)),
            exit: Mutex::new(None),
            exited: Condvar::new(),
        });
        lock(&self.state).spawned.push(Arc::clone(&spawn));
        let state = Arc::clone(&self.state);
        let server = Arc::clone(&spawn);
        thread::spawn(move || serve(&state, &server, stdin_r));
        Ok(ChildIo {
            stdin: Box::new(stdin_w),
            stdout: Box::new(stdout_r),
            stderr: Box::new(stderr_r),
            process: Box::new(FakeProcess(spawn)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    struct Client {
        io: ChildIo,
        out: BufReader<Box<dyn Read + Send>>,
    }

    impl Client {
        fn new(fake: &FakeImsg) -> Self {
            let mut io = fake.spawn().unwrap();
            let stdout = std::mem::replace(&mut io.stdout, Box::new(io::empty()));
            Self {
                io,
                out: BufReader::new(stdout),
            }
        }

        fn call(&mut self, id: u32, method: &str) {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method});
            writeln!(self.io.stdin, "{request}").unwrap();
            self.io.stdin.flush().unwrap();
        }

        fn read(&mut self) -> Option<Value> {
            let mut line = String::new();
            (self.out.read_line(&mut line).unwrap() > 0)
                .then(|| serde_json::from_str(&line).unwrap())
        }
    }

    #[test]
    fn fake_answers_scripted_methods() {
        let status = fixture("status-ready.json");
        let fake = FakeImsg::new().reply("status", status.clone());
        let mut client = Client::new(&fake);
        client.call(7, "status");
        let reply = client.read().unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"], status);
        client.call(8, "nope");
        let reply = client.read().unwrap();
        assert_eq!(reply["id"], 8);
        assert_eq!(reply["error"]["code"], -32601);
        assert_eq!(fake.requests().len(), 2);
        assert_eq!(fake.spawns(), 1);
    }

    #[test]
    fn fake_try_wait_is_none_while_live() {
        let fake = FakeImsg::new();
        let mut client = Client::new(&fake);
        assert_eq!(client.io.process.try_wait().unwrap(), None);
    }

    #[test]
    fn fake_exits_on_cue() {
        let fake = FakeImsg::new()
            .reply("status", json!({}))
            .exit_after(1, 255);
        let mut client = Client::new(&fake);
        client.call(1, "status");
        assert_eq!(client.read().unwrap()["id"], 1);
        assert!(client.read().is_none());
        assert_eq!(
            client.io.process.try_wait().unwrap(),
            Some(ExitKind::Code(255))
        );
        assert_eq!(client.io.process.wait().unwrap(), ExitKind::Code(255));
        // One-shot: the next spawn runs normally.
        let mut again = Client::new(&fake);
        again.call(1, "status");
        assert!(again.read().is_some());
    }

    #[test]
    fn fake_exit_counts_one_spawns_requests() {
        let fake = FakeImsg::new()
            .reply("status", json!({}))
            .exit_after(3, 255);
        let mut first = Client::new(&fake);
        let mut second = Client::new(&fake);
        // The second spawn's request does not bring the first one's exit closer.
        second.call(1, "status");
        assert_eq!(second.read().unwrap()["id"], 1);
        for id in 1..=3 {
            first.call(id, "status");
            assert_eq!(first.read().unwrap()["id"], id);
        }
        assert!(first.read().is_none());
        assert_eq!(first.io.process.wait().unwrap(), ExitKind::Code(255));
        // Used up by the first spawn to reach it.
        for id in 2..=4 {
            second.call(id, "status");
            assert_eq!(second.read().unwrap()["id"], id);
        }
        assert_eq!(second.io.process.try_wait().unwrap(), None);
    }

    #[test]
    fn fake_logs_requests_across_spawns() {
        let fake = FakeImsg::new().reply("status", json!({}));
        let mut first = Client::new(&fake);
        first.call(1, "status");
        first.read().unwrap();
        let mut second = Client::new(&fake);
        second.call(1, "chats.list");
        second.read().unwrap();
        let methods: Vec<Value> = fake
            .requests()
            .iter()
            .map(|request| request["method"].clone())
            .collect();
        assert_eq!(methods, ["status", "chats.list"]);
        assert_eq!(fake.spawns(), 2);
    }

    #[test]
    fn fake_closes_on_stdin_eof() {
        let fake = FakeImsg::new().stderr("starting");
        let Client { io, mut out } = Client::new(&fake);
        let ChildIo {
            stdin,
            mut stderr,
            mut process,
            ..
        } = io;
        drop(stdin);
        assert_eq!(out.fill_buf().unwrap(), b"");
        assert_eq!(process.wait().unwrap(), ExitKind::Code(0));
        let mut text = String::new();
        stderr.read_to_string(&mut text).unwrap();
        assert_eq!(text, "starting\n");
    }

    #[test]
    fn fake_reports_how_each_spawn_ended() {
        let fake = FakeImsg::new();
        let ChildIo {
            stdin, mut process, ..
        } = fake.spawn().unwrap();
        let mut killed = fake.spawn().unwrap();
        let _running = fake.spawn().unwrap();
        drop(stdin);
        assert_eq!(process.wait().unwrap(), ExitKind::Code(0));
        killed.process.kill();
        assert_eq!(
            fake.exits(),
            [Some(ExitKind::Code(0)), Some(ExitKind::Signal), None]
        );
    }

    #[test]
    fn fake_kill_reports_signal_and_closes_stdout() {
        let fake = FakeImsg::new();
        let mut client = Client::new(&fake);
        client.io.process.kill();
        assert!(client.read().is_none());
        assert_eq!(client.io.process.wait().unwrap(), ExitKind::Signal);
    }

    #[test]
    fn fake_consumes_one_shots_in_order_then_repeats() {
        let fake = FakeImsg::new()
            .error_once("send", json!({"code": 1, "message": "boom"}))
            .reply_once("send", json!("first"))
            .reply("send", json!("rest"));
        let mut client = Client::new(&fake);
        let mut answers = Vec::new();
        for id in 1..=3 {
            client.call(id, "send");
            answers.push(client.read().unwrap());
        }
        assert_eq!(answers[0]["error"]["message"], "boom");
        assert_eq!(answers[1]["result"], "first");
        assert_eq!(answers[2]["result"], "rest");
    }

    #[test]
    fn fake_delayed_reply_does_not_block_later_requests() {
        let fake = FakeImsg::new()
            .reply("slow", json!(1))
            .reply("fast", json!(2))
            .delay("slow", Duration::from_millis(150));
        let mut client = Client::new(&fake);
        client.call(1, "slow");
        client.call(2, "fast");
        assert_eq!(client.read().unwrap()["id"], 2);
        assert_eq!(client.read().unwrap()["id"], 1);
    }

    #[test]
    fn fake_notifies_after_reply_and_pushes_to_newest_spawn() {
        let note = json!({"jsonrpc": "2.0", "method": "message", "params": {}});
        let fake = FakeImsg::new()
            .reply("watch.subscribe", json!({"subscription": 1}))
            .notify_after("watch.subscribe", note.clone());
        let mut client = Client::new(&fake);
        client.call(1, "watch.subscribe");
        assert_eq!(client.read().unwrap()["id"], 1);
        assert_eq!(client.read().unwrap(), note);
        let pushed = json!({"jsonrpc": "2.0", "method": "other"});
        fake.clone().push(&pushed);
        assert_eq!(client.read().unwrap(), pushed);
    }
}
