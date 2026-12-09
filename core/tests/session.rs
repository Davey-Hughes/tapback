//! The session runner against the scripted imsg: real threads and pipes, clocks in milliseconds.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde_json::json;
use tapback_core::attach::Opener;
use tapback_core::imsg::child::{ChildIo, ExitKind, Spawner};
use tapback_core::log::ProtocolLog;
use tapback_core::session::{
    Action, Body, ChatView, ConversationView, Event, LinkState, MessageKey, SeenMap, Session,
    SessionOptions, Timing,
};
use tapback_core::test_support::{FakeImsg, fixture};

/// How long a test waits for an event before it fails. Far past what any step takes, so only a
/// session that is stuck reaches it.
const WAIT: Duration = Duration::from_secs(10);
/// Chat 1 of chats.json, which the Mac counts as unread.
const CHAT_1_GUID: &str = "iMessage;-;+15555550101";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn timing() -> Timing {
    Timing {
        tick: ms(5),
        contacts_poll: ms(20),
        contacts_give_up: ms(2_000),
        // Past the end of any test: a list fetched again would undo a move a test waits for.
        chats_refresh: ms(600_000),
        backoff_start: ms(20),
        backoff_max: ms(200),
        backoff_reset_after: ms(1_000),
    }
}

fn at(time: &str) -> Timestamp {
    time.parse().unwrap()
}

struct NoOpener;

impl Opener for NoOpener {
    fn open(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }
}

fn options(spawner: Arc<dyn Spawner>, state_dir: &Path) -> SessionOptions {
    SessionOptions {
        spawner,
        fetcher: None,
        opener: Arc::new(NoOpener),
        state_dir: state_dir.to_owned(),
        cache_dir: state_dir.join("cache"),
        read_only: false,
        log: None,
        timing: timing(),
    }
}

/// A fake that passes the startup checks and lists the fixture's chats.
fn ready_fake() -> FakeImsg {
    FakeImsg::new()
        .reply("status", fixture("status-ready.json"))
        .reply("watch.subscribe", json!({"subscription": 1}))
        .reply("chats.list", fixture("chats.json"))
}

/// An open session and its events, which a helper thread reads so that a test can stop waiting:
/// `next_event` itself has no timeout.
struct Run {
    session: Arc<Session>,
    events: Receiver<Event>,
    dir: tempfile::TempDir,
}

impl Run {
    fn open(spawner: Arc<dyn Spawner>) -> Self {
        Self::open_in(tempfile::tempdir().unwrap(), spawner)
    }

    /// Opens with `dir` as the state directory.
    fn open_in(dir: tempfile::TempDir, spawner: Arc<dyn Spawner>) -> Self {
        let options = options(spawner, dir.path());
        Self::open_with(dir, options)
    }

    /// Opens with `options`, whose state directory is `dir`.
    fn open_with(dir: tempfile::TempDir, options: SessionOptions) -> Self {
        let session = Arc::new(Session::open(options));
        let (tx, events) = mpsc::channel();
        let reader = Arc::clone(&session);
        thread::spawn(move || {
            while let Some(event) = reader.next_event() {
                if tx.send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            session,
            events,
            dir,
        }
    }

    /// The next event; fails the test after `WAIT`.
    fn next(&self) -> Event {
        self.events
            .recv_timeout(WAIT)
            .unwrap_or_else(|e| panic!("no event within {WAIT:?}: {e}"))
    }

    /// Skips events until `pick` takes one; fails the test after `WAIT`.
    fn until<T>(&self, what: &str, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(event) => {
                    if let Some(found) = pick(event) {
                        return found;
                    }
                }
                Err(e) => panic!("{what}: none within {WAIT:?} ({e})"),
            }
        }
    }

    fn chats(&self) -> Vec<ChatView> {
        self.until("a chat list", |event| match event {
            Event::Chats(chats) => Some(chats),
            _ => None,
        })
    }

    /// Skips events until a conversation that `pick` accepts; fails the test after `WAIT`.
    fn conversation_where(
        &self,
        what: &str,
        mut pick: impl FnMut(&ConversationView) -> bool,
    ) -> ConversationView {
        self.until(what, |event| match event {
            Event::Conversation(Some(view)) if pick(&view) => Some(view),
            _ => None,
        })
    }

    fn seen_path(&self) -> PathBuf {
        self.dir.path().join("seen.toml")
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.session.close();
    }
}

fn ids(chats: &[ChatView]) -> Vec<i64> {
    chats.iter().map(|chat| chat.id).collect()
}

#[test]
fn opens_lists_and_streams() {
    let fake = ready_fake();
    let run = Run::open(Arc::new(fake.clone()));
    assert_eq!(run.next(), Event::Link(LinkState::Connecting));
    assert_eq!(run.next(), Event::Link(LinkState::Connected));
    let Event::Chats(chats) = run.next() else {
        panic!("not a chat list");
    };
    let titles: Vec<&str> = chats.iter().map(|chat| chat.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Alex Example",
            "Weekend plans",
            "+15555550102, +15555550103",
            "sam@example.com"
        ]
    );

    // Chat 1 is first already, so a row for chat 2 is what shows a move.
    let mut row = fixture("notify-new.json");
    row["params"]["message"]["chat_id"] = json!(2);
    fake.push(&row);
    let Event::Chats(chats) = run.next() else {
        panic!("not a chat list");
    };
    assert_eq!(ids(&chats), [2, 1, 3, 4]);
    assert_eq!(chats[0].last_message_at, Some(at("2026-12-09T13:00:00Z")));
}

#[test]
fn close_ends_with_ended() {
    let fake = ready_fake();
    let run = Run::open(Arc::new(fake.clone()));
    run.chats();
    run.session.close();
    let fatal = run.until("the end", |event| match event {
        Event::Ended { fatal } => Some(fatal),
        _ => None,
    });
    assert_eq!(fatal, None);
    // The reading thread got `None` and let go of its sender, so nothing came after `Ended`.
    assert_eq!(
        run.events.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert_eq!(run.session.next_event(), None);
    // Code 0: the fake read the end of its stdin rather than being killed.
    assert_eq!(fake.exits(), [Some(ExitKind::Code(0))]);
    // A second close changes nothing.
    run.session.close();
}

#[test]
fn session_is_send_and_sync() {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<Session>();
}

#[test]
fn dropping_the_session_closes_the_link() {
    let fake = ready_fake();
    let dir = tempfile::tempdir().unwrap();
    drop(Session::open(options(Arc::new(fake.clone()), dir.path())));
    assert_eq!(fake.exits(), [Some(ExitKind::Code(0))]);
}

#[test]
fn a_refused_startup_stops_the_link_and_starts_another() {
    let fake = ready_fake().error_once(
        "status",
        json!({"code": -32603, "message": "synthetic failure"}),
    );
    let run = Run::open(Arc::new(fake.clone()));
    assert_eq!(run.next(), Event::Link(LinkState::Connecting));
    assert_eq!(
        run.next(),
        Event::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: ms(20)
        })
    );
    assert_eq!(run.next(), Event::Link(LinkState::Connected));
    run.chats();
    run.session.close();
    assert_eq!(
        fake.exits(),
        [Some(ExitKind::Code(0)), Some(ExitKind::Code(0))],
        "each link ended by its stdin closing"
    );
}

/// Panics where the session's thread starts the child.
struct PanickingSpawner;

impl Spawner for PanickingSpawner {
    fn spawn(&self) -> io::Result<ChildIo> {
        panic!("synthetic spawner panic")
    }
}

#[test]
fn a_panic_on_the_session_thread_ends_it() {
    let run = Run::open(Arc::new(PanickingSpawner));
    assert_eq!(
        run.next(),
        Event::Ended {
            fatal: Some("synthetic spawner panic".to_owned())
        }
    );
    assert_eq!(
        run.events.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
}

/// The fake behind a stdout whose first read panics, so the link's reader thread dies without
/// reporting the end.
struct DyingReader(FakeImsg);

struct PanicOnRead;

impl Read for PanicOnRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("synthetic reader panic")
    }
}

impl Spawner for DyingReader {
    fn spawn(&self) -> io::Result<ChildIo> {
        let mut io = self.0.spawn()?;
        io.stdout = Box::new(PanicOnRead);
        Ok(io)
    }
}

#[test]
fn a_link_whose_reader_dies_still_ends() {
    let run = Run::open(Arc::new(DyingReader(ready_fake())));
    assert_eq!(run.next(), Event::Link(LinkState::Connecting));
    assert_eq!(
        run.next(),
        Event::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: ms(20)
        })
    );
}

#[test]
fn the_seen_file_is_read_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut seen = SeenMap::default();
    seen.record(CHAT_1_GUID, at("2026-12-09T12:30:00Z"));
    seen.save(&dir.path().join("seen.toml")).unwrap();
    let run = Run::open_in(dir, Arc::new(ready_fake()));
    let chats = run.chats();
    assert_eq!(chats[0].id, 1);
    assert!(!chats[0].unread);
}

#[test]
fn seeing_a_chat_saves_it() {
    let run = Run::open(Arc::new(ready_fake()));
    assert!(run.chats()[0].unread);
    run.session.send(Action::Seen { chat_id: 1 });
    let chats = run.chats();
    assert_eq!(chats[0].id, 1);
    assert!(!chats[0].unread);
    // The save comes before the list that shows the dot gone.
    assert_eq!(
        SeenMap::load(&run.seen_path()).get(CHAT_1_GUID),
        Some(at("2026-12-09T12:30:00Z"))
    );
}

#[test]
fn a_chat_seen_in_another_window_loses_its_dot() {
    let run = Run::open(Arc::new(ready_fake()));
    assert!(run.chats()[0].unread);
    let mut other = SeenMap::default();
    other.record(CHAT_1_GUID, at("2026-12-09T12:30:00Z"));
    other.save(&run.seen_path()).unwrap();
    let chats = run.chats();
    assert_eq!(chats[0].id, 1);
    assert!(!chats[0].unread);
}

/// A full first page for chat 1: the direct fixture's rows, then rows after them.
fn first_page() -> serde_json::Value {
    let mut page = fixture("history-direct.json");
    let rows = page["messages"].as_array_mut().unwrap();
    for i in 0..47_i64 {
        rows.push(json!({
            "id": 200 + i, "chat_id": 1, "guid": format!("PAD-{i}"),
            "sender": "+15555550101", "is_from_me": false, "text": "filler",
            "created_at": format!("2026-12-09T14:{i:02}:00.000Z"),
            "attachments": [], "reactions": []
        }));
    }
    page
}

#[test]
fn history_paging_and_live_updates_reach_the_view() {
    let fake = ready_fake()
        .reply_once("messages.history", first_page())
        .reply_once(
            "messages.history",
            json!({"messages": [{
                "id": 90, "chat_id": 1, "guid": "OLD-1", "sender": "+15555550101",
                "is_from_me": false, "text": "Earlier", "attachments": [], "reactions": [],
                "created_at": "2026-12-09T11:00:00.000Z"
            }]}),
        );
    let run = Run::open(Arc::new(fake.clone()));
    run.chats();
    run.session.send(Action::OpenChat { chat_id: 1 });
    let first = run.conversation_where("the first page", |view| view.messages.len() == 50);
    assert!(first.has_older);

    run.session.send(Action::LoadOlder);
    let merged = run.conversation_where("the older page", |view| view.messages.len() == 51);
    assert_eq!(merged.messages[0].key, MessageKey::Row(90));
    assert_eq!(merged.messages[1].key, MessageKey::Row(101));
    assert!(!merged.has_older && !merged.loading_older);
    let history: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "messages.history")
        .collect();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["params"]["end"], "2026-12-09T12:00:00.000Z");

    // The edit rewrites message 102 in place; the reaction is one kind its row does not have.
    let mut edit = fixture("notify-edited.json");
    edit["params"]["message"]["id"] = json!(102);
    edit["params"]["message"]["guid"] = json!("MSG-0002");
    edit["params"]["message"]["text"] = json!("Yes, 12:15 works.");
    fake.push(&edit);
    let edited = run.conversation_where("the edit", |view| {
        view.messages
            .iter()
            .any(|m| m.key == MessageKey::Row(102) && m.edited)
    });
    let row = edited
        .messages
        .iter()
        .find(|m| m.key == MessageKey::Row(102))
        .unwrap();
    assert_eq!(row.body, Body::Text("Yes, 12:15 works.".to_owned()));

    let mut reaction = fixture("notify-reaction.json");
    reaction["params"]["message"]["reaction_type"] = json!("love");
    fake.push(&reaction);
    let reacted = run.conversation_where("the reaction", |view| {
        view.messages
            .iter()
            .any(|m| m.key == MessageKey::Row(102) && m.reactions.len() == 2)
    });
    let row = reacted
        .messages
        .iter()
        .find(|m| m.key == MessageKey::Row(102))
        .unwrap();
    let kinds: Vec<&str> = row.reactions.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(kinds, ["like", "love"]);
}

/// Opens a session that writes its protocol log beside the state; returns the log's path.
fn logged(dir: tempfile::TempDir) -> (Run, PathBuf) {
    let path = dir.path().join("protocol.log");
    let mut options = options(Arc::new(ready_fake()), dir.path());
    options.log = Some(ProtocolLog::open(&path).unwrap());
    (Run::open_with(dir, options), path)
}

/// Waits until the log holds `line`; fails the test after `WAIT`.
fn wait_for_line(path: &Path, line: &str) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.contains(line) {
            return text;
        }
        assert!(Instant::now() < deadline, "{line:?} not logged:\n{text}");
        thread::sleep(ms(5));
    }
}

#[test]
fn a_garbled_seen_file_at_open_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("seen.toml"), "[seen\nnot toml at all").unwrap();
    let (run, log) = logged(dir);
    // The session goes on with an empty map, so chat 1 keeps its dot.
    assert!(run.chats()[0].unread);
    let text = wait_for_line(&log, " seen not read InvalidData\n");
    assert!(!text.contains("seen.toml"), "{text}");
}

#[test]
fn a_garbled_seen_file_saved_later_is_logged() {
    let (run, log) = logged(tempfile::tempdir().unwrap());
    run.chats();
    // Written beside it and renamed in, so no tick reads it half written.
    let tmp = run.dir.path().join("seen.toml.tmp");
    std::fs::write(&tmp, "[seen\nnot toml at all").unwrap();
    std::fs::rename(&tmp, run.seen_path()).unwrap();
    let text = wait_for_line(&log, " seen not read InvalidData\n");
    // A first run has no file, which is not worth a line.
    assert!(!text.contains("NotFound"), "{text}");
}
