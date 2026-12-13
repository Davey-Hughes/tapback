//! The session runner against the scripted imsg: real threads and pipes, clocks in milliseconds.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use jiff::Timestamp;
use serde_json::json;
use tapback_core::attach::Fetcher;
use tapback_core::config::CacheConfig;
use tapback_core::imsg::child::{ChildIo, ExitKind, Spawner};
use tapback_core::log::ProtocolLog;
use tapback_core::session::{
    Action, AttachmentState, Body, ChatView, ConversationView, Event, FailReason, LinkState,
    MessageKey, Notice, PreviewOptions, PreviewState, SeenMap, SendState, Session, SessionOptions,
    Timing,
};
use tapback_core::stage::LocalFileStager;
use tapback_core::test_support::{FakeConverter, FakeImsg, NoOpener, RecordingOpener, fixture};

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
        prune_interval: ms(600_000),
        send_status_fast: ms(20),
        send_status_slow: ms(60),
    }
}

fn at(time: &str) -> Timestamp {
    time.parse().unwrap()
}

fn options(spawner: Arc<dyn Spawner>, state_dir: &Path) -> SessionOptions {
    SessionOptions {
        spawner,
        fetcher: None,
        opener: Arc::new(NoOpener),
        stager: Arc::new(LocalFileStager),
        state_dir: state_dir.to_owned(),
        cache_dir: state_dir.join("cache"),
        read_only: false,
        log: None,
        timing: timing(),
        previews: None,
        cache: CacheConfig::default(),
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

#[test]
fn survives_child_exit() {
    // The first link's third request, chats.list, is its last: the fake answers it and exits as
    // ssh does when the connection drops. The row the subscription delivers sets the cursor.
    let fake = ready_fake()
        .notify_after("watch.subscribe", fixture("notify-new.json"))
        .exit_after(3, 255);
    let run = Run::open(Arc::new(fake.clone()));
    assert_eq!(run.next(), Event::Link(LinkState::Connecting));
    assert_eq!(run.next(), Event::Link(LinkState::Connected));
    let retry = run.until("the drop", |event| match event {
        Event::Link(state @ LinkState::Reconnecting { .. }) => Some(state),
        _ => None,
    });
    assert_eq!(
        retry,
        LinkState::Reconnecting {
            attempt: 1,
            retry_in: ms(20)
        }
    );
    run.until("the link back", |event| {
        (event == Event::Link(LinkState::Connected)).then_some(())
    });

    assert_eq!(fake.spawns(), 2);
    assert_eq!(fake.exits()[0], Some(ExitKind::Code(255)));
    let subscribes: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "watch.subscribe")
        .map(|request| request["params"].clone())
        .collect();
    assert_eq!(
        subscribes,
        [
            json!({"attachments": true, "include_reactions": true}),
            json!({"attachments": true, "include_reactions": true, "since_rowid": 301}),
        ]
    );
}

/// Stands in for the copier only ssh mode has, which is what tells the session that imsg runs
/// behind ssh.
struct NoFetcher;

impl Fetcher for NoFetcher {
    fn fetch(
        &self,
        _remote: &str,
        _dest: &mut dyn Write,
        _progress: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        Err(io::Error::other("synthetic: nothing to copy"))
    }
}

#[test]
fn an_ssh_refusal_stops_the_retries() {
    // ssh's 255, with its refusal on stderr. ssh refuses before imsg runs, so the startup status
    // gets no answer: the fake drops a delayed reply when it exits.
    let fake = ready_fake()
        .stderr("synthetic@synthetic-mac: Permission denied (publickey).")
        .delay("status", ms(1))
        .exit_after(1, 255);
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(Arc::new(fake.clone()), dir.path());
    options.fetcher = Some(Arc::new(NoFetcher));
    let run = Run::open_with(dir, options);
    assert_eq!(run.next(), Event::Link(LinkState::Connecting));
    assert_eq!(
        run.next(),
        Event::Link(LinkState::Failed {
            reason: FailReason::SshRefused {
                detail: vec!["synthetic@synthetic-mac: Permission denied (publickey).".to_owned()]
            }
        })
    );
    // Many times the first wait, and no second start.
    thread::sleep(ms(200));
    assert_eq!(fake.spawns(), 1);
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
    assert_eq!(history[1]["params"]["end"], "2026-12-09T12:00:00.001Z");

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

    // Changing the reactor's tapback replaces their prior `like` with `love`.
    let mut reaction = fixture("notify-reaction.json");
    reaction["params"]["message"]["reaction_type"] = json!("love");
    fake.push(&reaction);
    let reacted = run.conversation_where("the reaction", |view| {
        view.messages
            .iter()
            .any(|m| m.key == MessageKey::Row(102) && m.reactions.iter().any(|r| r.kind == "love"))
    });
    let row = reacted
        .messages
        .iter()
        .find(|m| m.key == MessageKey::Row(102))
        .unwrap();
    let kinds: Vec<&str> = row.reactions.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(kinds, ["love"]);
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

#[test]
fn send_round_trip_with_fake() {
    let mut echo = fixture("notify-new.json");
    let row = echo["params"]["message"].as_object_mut().unwrap();
    row.remove("sender_name");
    row.insert("id".to_owned(), json!(900));
    row.insert("guid".to_owned(), json!("MSG-0900"));
    row.insert("sender".to_owned(), json!("+15555550100"));
    row.insert("is_from_me".to_owned(), json!(true));
    row.insert("is_read".to_owned(), json!(true));
    row.insert("text".to_owned(), json!("On my way"));
    let fake = ready_fake()
        .reply("messages.history", fixture("history-direct.json"))
        .reply("send", json!({"ok": true, "id": 900, "guid": "MSG-0900"}))
        .notify_after("send", echo);
    let run = Run::open(Arc::new(fake.clone()));
    run.chats();
    run.session.send(Action::OpenChat { chat_id: 1 });
    run.conversation_where("the chat, ready to send", |view| {
        view.messages.len() == 3 && view.can_send
    });

    run.session.send(Action::SendText {
        text: "On my way".to_owned(),
    });
    let sending = run.conversation_where("the local row", |view| {
        view.messages.iter().any(|m| m.key == MessageKey::Local(1))
    });
    let local = sending
        .messages
        .iter()
        .find(|m| m.key == MessageKey::Local(1))
        .unwrap();
    assert_eq!(local.send_state, Some(SendState::Sending));

    // One row, not two: the echo takes the local row's place.
    let sent = run.conversation_where("the echo", |view| {
        view.messages.iter().any(|m| m.key == MessageKey::Row(900))
    });
    let keys: Vec<MessageKey> = sent.messages.iter().map(|m| m.key).collect();
    assert_eq!(
        keys,
        [
            MessageKey::Row(101),
            MessageKey::Row(102),
            MessageKey::Row(103),
            MessageKey::Row(900)
        ]
    );
    let sends: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "send")
        .collect();
    assert_eq!(sends.len(), 1);
    assert_eq!(
        sends[0]["params"],
        json!({"chat_guid": CHAT_1_GUID, "text": "On my way"})
    );
}

/// The send state of the conversation's local row `local`, if it shows one.
fn local_state(view: &ConversationView, local: u64) -> Option<SendState> {
    view.messages
        .iter()
        .find(|m| m.key == MessageKey::Local(local))
        .and_then(|m| m.send_state)
}

#[test]
fn a_blocked_send_lane_restarts_the_link() {
    let fake = ready_fake()
        .reply("messages.history", fixture("history-direct.json"))
        .error_once("send", fixture("error-send-blocked.json"));
    let run = Run::open(Arc::new(fake.clone()));
    run.chats();
    run.session.send(Action::OpenChat { chat_id: 1 });
    run.conversation_where("the chat, ready to send", |view| {
        view.messages.len() == 3 && view.can_send
    });

    run.session.send(Action::SendText {
        text: "On my way".to_owned(),
    });
    run.until("the notice", |event| {
        (event == Event::Notice(Notice::SendBlocked)).then_some(())
    });
    let blocked = run.conversation_where("the row not sent", |view| {
        local_state(view, 1) == Some(SendState::NotSent)
    });
    assert!(!blocked.can_send);

    // Only a new child clears the lane, so sending is offered again once the next link is up.
    let back = run.conversation_where("sending offered again", |view| view.can_send);
    assert_eq!(local_state(&back, 1), Some(SendState::NotSent));
    assert_eq!(fake.spawns(), 2);
    // A send the lane refused is never sent again on its own.
    let sends = fake
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "send")
        .count();
    assert_eq!(sends, 1);
}

/// The photo on message 103 of history-direct.json, where imsg says it is on the Mac.
const PHOTO: &str = "/Users/example/Library/Messages/Attachments/ab/11/IMG_0001.heic";
/// What the fake copier writes, one chunk at a time.
const CHUNKS: [&[u8]; 3] = [b"synthetic ", b"photo ", b"bytes"];

/// Copies by writing `CHUNKS`, and records each path it is asked for. Clones share the record.
#[derive(Clone, Default)]
struct ChunkFetcher {
    asked: Arc<Mutex<Vec<String>>>,
}

impl ChunkFetcher {
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl Fetcher for ChunkFetcher {
    fn fetch(
        &self,
        remote: &str,
        dest: &mut dyn Write,
        progress: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        self.asked.lock().unwrap().push(remote.to_owned());
        let mut done = 0;
        for chunk in CHUNKS {
            dest.write_all(chunk)?;
            done += chunk.len() as u64;
            progress(done);
        }
        Ok(())
    }
}

/// A session in ssh mode, copying with `fetcher` and opening with `opener`, with chat 1 open on
/// history-direct.json.
fn photo_chat(fetcher: &ChunkFetcher, opener: &RecordingOpener) -> Run {
    let fake = ready_fake().reply("messages.history", fixture("history-direct.json"));
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(Arc::new(fake), dir.path());
    options.fetcher = Some(Arc::new(fetcher.clone()));
    options.opener = Arc::new(opener.clone());
    let run = Run::open_with(dir, options);
    run.chats();
    run.session.send(Action::OpenChat { chat_id: 1 });
    run.conversation_where("the chat", |view| view.messages.len() == 3);
    run
}

/// The photo's next state; fails the test after `WAIT`.
fn photo_state(run: &Run) -> AttachmentState {
    run.until("the photo's state", |event| match event {
        Event::Attachment {
            message_id: 103,
            index: 0,
            state,
        } => Some(state),
        _ => None,
    })
}

/// Where the session keeps its copy of the photo.
fn photo_cached(run: &Run) -> PathBuf {
    run.dir
        .path()
        .join("cache/attachments/MSG-0003-0/IMG_0001.heic")
}

const COPYING: AttachmentState = AttachmentState::Fetching {
    done: 0,
    total: Some(2_048_000),
};

#[test]
fn fetch_then_open() {
    let fetcher = ChunkFetcher::default();
    let opener = RecordingOpener::default();
    let run = photo_chat(&fetcher, &opener);
    run.session.send(Action::OpenAttachment {
        message_id: 103,
        index: 0,
    });
    assert_eq!(photo_state(&run), COPYING);
    // This copy ends long before the first progress report is due, so the end comes next unless
    // a slow run lets a report in first; any such report is skipped.
    let end = loop {
        match photo_state(&run) {
            AttachmentState::Fetching { .. } => {}
            end => break end,
        }
    };
    assert_eq!(end, AttachmentState::Opened);

    let cached = photo_cached(&run);
    assert_eq!(opener.opened(), [cached.as_path()]);
    assert_eq!(fetcher.asked(), [PHOTO]);
    assert_eq!(fs::read(&cached).unwrap(), CHUNKS.concat());
    // The part file was renamed into place, so the copy is all that is left.
    let names: Vec<_> = fs::read_dir(cached.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, [cached.file_name().unwrap().to_owned()]);
}

const CACHED_PHOTO_BYTES: &[u8] = b"synthetic earlier copy";

/// Opens `photo_chat` with a pre-existing cached copy of message 103's photo, optionally backdated
/// to `modified`.
fn cached_photo_chat(
    fetcher: &ChunkFetcher,
    opener: &RecordingOpener,
    modified: Option<SystemTime>,
) -> (Run, PathBuf) {
    let run = photo_chat(fetcher, opener);
    let cached = photo_cached(&run);
    fs::create_dir_all(cached.parent().unwrap()).unwrap();
    fs::write(&cached, CACHED_PHOTO_BYTES).unwrap();
    if let Some(time) = modified {
        File::open(&cached).unwrap().set_modified(time).unwrap();
    }
    (run, cached)
}

#[test]
fn cached_file_skips_fetch() {
    let fetcher = ChunkFetcher::default();
    let opener = RecordingOpener::default();
    let (run, cached) = cached_photo_chat(&fetcher, &opener, None);

    run.session.send(Action::OpenAttachment {
        message_id: 103,
        index: 0,
    });
    assert_eq!(photo_state(&run), COPYING);
    assert_eq!(photo_state(&run), AttachmentState::Opened);
    assert_eq!(opener.opened(), [cached.as_path()]);
    assert_eq!(fetcher.asked(), Vec::<String>::new());
    assert_eq!(fs::read(&cached).unwrap(), CACHED_PHOTO_BYTES);
}

fn preview_options(
    spawner: Arc<dyn Spawner>,
    state_dir: &Path,
    cache_dir: PathBuf,
    converter: &FakeConverter,
) -> SessionOptions {
    let mut opts = options(spawner, state_dir);
    opts.cache_dir = cache_dir;
    opts.previews = Some(PreviewOptions {
        converter: Arc::new(converter.clone()),
        prefetch_max_bytes: 10 * 1024 * 1024,
    });
    opts
}

fn find_preview(view: &ConversationView, message_id: i64, index: usize) -> Option<&PreviewState> {
    view.messages
        .iter()
        .find(|m| m.key == MessageKey::Row(message_id))
        .and_then(|m| m.attachments.get(index))
        .map(|a| &a.preview)
}

fn preview_of(view: &ConversationView, message_id: i64, index: usize) -> &PreviewState {
    find_preview(view, message_id, index)
        .unwrap_or_else(|| panic!("message {message_id} attachment {index} missing"))
}

fn wait_until_file(path: &Path) {
    let deadline = Instant::now() + WAIT;
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "file not created: {}",
            path.display()
        );
        thread::sleep(ms(5));
    }
}

fn wait_until_removed(path: &Path) {
    let deadline = Instant::now() + WAIT;
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "file still exists: {}",
            path.display()
        );
        thread::sleep(ms(5));
    }
}

#[test]
fn prefetches_recent_photos_and_hits_cache_without_converting() {
    let shared_cache = tempfile::tempdir().unwrap();
    let cache_dir = shared_cache.path().join("cache");
    let small_dest = cache_dir.join("previews/MSG-P001-0.jpg");
    let large_dest = cache_dir.join("previews/MSG-P002-0.jpg");

    let first_converter = FakeConverter::new().bytes(b"synthetic preview jpeg".to_vec());
    let fake1 = ready_fake().reply("messages.history", fixture("history-photos.json"));
    let dir1 = tempfile::tempdir().unwrap();
    let opts1 = preview_options(
        Arc::new(fake1),
        dir1.path(),
        cache_dir.clone(),
        &first_converter,
    );
    let run1 = Run::open_with(dir1, opts1);
    run1.chats();
    run1.session.send(Action::OpenChat { chat_id: 1 });

    let view = run1.conversation_where("small photo preview ready", |view| {
        find_preview(view, 101, 0) == Some(&PreviewState::Ready(small_dest.clone()))
    });
    assert_eq!(fs::read(&small_dest).unwrap(), b"synthetic preview jpeg");
    assert_eq!(first_converter.calls(), 1);
    for id in [102, 103, 104, 105] {
        assert_eq!(*preview_of(&view, id, 0), PreviewState::None, "msg {id}");
    }

    run1.session.send(Action::LoadPreview {
        message_id: 102,
        index: 0,
    });
    run1.conversation_where("large photo preview ready", |view| {
        find_preview(view, 102, 0) == Some(&PreviewState::Ready(large_dest.clone()))
    });
    assert!(large_dest.is_file());
    assert_eq!(first_converter.calls(), 2);
    drop(run1);

    let old = SystemTime::now() - Duration::from_secs(120);
    File::open(&small_dest).unwrap().set_modified(old).unwrap();

    let second_converter = FakeConverter::new();
    let fake2 = ready_fake().reply("messages.history", fixture("history-photos.json"));
    let dir2 = tempfile::tempdir().unwrap();
    let opts2 = preview_options(Arc::new(fake2), dir2.path(), cache_dir, &second_converter);
    let run2 = Run::open_with(dir2, opts2);
    run2.chats();
    run2.session.send(Action::OpenChat { chat_id: 1 });
    run2.conversation_where("reopened small photo hits cache", |view| {
        find_preview(view, 101, 0) == Some(&PreviewState::Ready(small_dest.clone()))
    });
    assert_eq!(second_converter.calls(), 0);
    assert!(fs::metadata(&small_dest).unwrap().modified().unwrap() > old);

    run2.session.send(Action::LoadPreview {
        message_id: 102,
        index: 0,
    });
    run2.conversation_where("clicked large photo hits cache", |view| {
        find_preview(view, 102, 0) == Some(&PreviewState::Ready(large_dest.clone()))
    });
    assert_eq!(second_converter.calls(), 0);
}

#[test]
fn live_photo_in_other_chat_is_ready_when_opened() {
    let text_msg = fixture("history-direct.json")["messages"][0].clone();
    let live_msg = fixture("notify-photo.json")["params"]["message"].clone();
    let fake = ready_fake()
        .reply_once("messages.history", json!({"messages": [text_msg]}))
        .reply_once("messages.history", json!({"messages": [live_msg]}));
    let converter = FakeConverter::new();
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let opts = preview_options(
        Arc::new(fake.clone()),
        dir.path(),
        cache_dir.clone(),
        &converter,
    );
    let run = Run::open_with(dir, opts);
    run.chats();
    run.session.send(Action::OpenChat { chat_id: 1 });
    run.conversation_where("chat 1 loaded", |view| {
        view.chat_id == 1 && view.messages.len() == 1
    });

    fake.push(&fixture("notify-photo.json"));
    run.chats();
    let dest = cache_dir.join("previews/MSG-P201-0.jpg");
    wait_until_file(&dest);
    assert_eq!(converter.calls(), 1);

    run.session.send(Action::OpenChat { chat_id: 2 });
    let chat2 = run.conversation_where("chat 2 photo ready", |view| {
        view.chat_id == 2 && find_preview(view, 302, 0) == Some(&PreviewState::Ready(dest.clone()))
    });
    assert_eq!(*preview_of(&chat2, 302, 0), PreviewState::Ready(dest));
    assert_eq!(converter.calls(), 1);
    assert_eq!(
        converter.asked(),
        ["/Users/example/Library/Messages/Attachments/cd/21/IMG_0201.heic"]
    );
}

fn small_photo_msg(guid_prefix: &str, id: i64) -> serde_json::Value {
    json!({
        "id": id,
        "chat_id": 1,
        "guid": format!("{guid_prefix}-{id}"),
        "sender": "+15555550101",
        "is_from_me": false,
        "text": "",
        "created_at": format!("2026-12-09T12:0{id}:00.000Z"),
        "attachments": [{
            "transfer_name": format!("IMG_{id}.heic"),
            "mime_type": "image/heic",
            "total_bytes": 1000,
            "missing": false,
            "original_path": format!("/Users/example/Library/Messages/Attachments/ab/{id}.heic"),
        }],
        "reactions": [],
    })
}

#[test]
fn panicking_converter_reports_preview_failure() {
    let history = json!({
        "messages": [
            small_photo_msg("MSG-PANIC", 1),
            small_photo_msg("MSG-PANIC", 2),
            small_photo_msg("MSG-PANIC", 3),
        ]
    });
    let fake = ready_fake().reply("messages.history", history);
    let converter = FakeConverter::new()
        .panic_once_for(
            "/Users/example/Library/Messages/Attachments/ab/3.heic",
            "synthetic panic slot 1",
        )
        .panic_once_for(
            "/Users/example/Library/Messages/Attachments/ab/2.heic",
            "synthetic panic slot 2",
        );
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("protocol.log");
    let mut opts = preview_options(
        Arc::new(fake),
        dir.path(),
        dir.path().join("cache"),
        &converter,
    );
    opts.log = Some(ProtocolLog::open(&log_path).unwrap());
    let run = Run::open_with(dir, opts);
    run.chats();
    run.session.send(Action::OpenChat { chat_id: 1 });

    let dest1 = run.dir.path().join("cache/previews/MSG-PANIC-1-0.jpg");
    let view = run.conversation_where("slots recover after panics", |view| {
        matches!(find_preview(view, 3, 0), Some(PreviewState::Failed(_)))
            && matches!(find_preview(view, 2, 0), Some(PreviewState::Failed(_)))
            && find_preview(view, 1, 0) == Some(&PreviewState::Ready(dest1.clone()))
    });
    assert!(matches!(preview_of(&view, 3, 0), PreviewState::Failed(_)));
    assert!(matches!(preview_of(&view, 2, 0), PreviewState::Failed(_)));

    let text = wait_for_line(&log_path, " preview failed Other\n");
    assert!(!text.contains("IMG_3.heic"), "{text}");
    assert!(!text.contains("synthetic panic"), "{text}");

    let dest3 = run.dir.path().join("cache/previews/MSG-PANIC-3-0.jpg");
    run.session.send(Action::LoadPreview {
        message_id: 3,
        index: 0,
    });
    run.conversation_where("retried photo after panic succeeds", |view| {
        find_preview(view, 3, 0) == Some(&PreviewState::Ready(dest3.clone()))
    });
}

#[test]
fn session_prunes_cache_on_startup() {
    let dir = tempfile::tempdir().unwrap();
    let old_preview = dir.path().join("cache/previews/MSG-OLD-0.jpg");
    fs::create_dir_all(old_preview.parent().unwrap()).unwrap();
    fs::write(&old_preview, b"stale preview").unwrap();
    let expired = SystemTime::now() - Duration::from_hours(24 * 31);
    File::open(&old_preview)
        .unwrap()
        .set_modified(expired)
        .unwrap();

    let log_path = dir.path().join("protocol.log");
    let mut opts = options(Arc::new(ready_fake()), dir.path());
    opts.log = Some(ProtocolLog::open(&log_path).unwrap());
    let run = Run::open_with(dir, opts);
    run.chats();

    let text = wait_for_line(
        &log_path,
        " cache pruned part=0 expired=1 evicted=0 dirs=0\n",
    );
    wait_until_removed(&old_preview);
    assert!(!text.contains("MSG-OLD-0.jpg"), "{text}");
    assert!(!text.contains("previews"), "{text}");
}

#[test]
fn session_prunes_cache_periodically() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("protocol.log");
    let mut opts = options(Arc::new(ready_fake()), dir.path());
    opts.timing.prune_interval = ms(20);
    opts.log = Some(ProtocolLog::open(&log_path).unwrap());
    let run = Run::open_with(dir, opts);
    run.chats();
    wait_for_line(
        &log_path,
        " cache pruned part=0 expired=0 evicted=0 dirs=0\n",
    );

    let late_preview = run.dir.path().join("cache/previews/MSG-LATE-0.jpg");
    fs::create_dir_all(late_preview.parent().unwrap()).unwrap();
    fs::write(&late_preview, b"expired later").unwrap();
    let expired = SystemTime::now() - Duration::from_hours(24 * 31);
    File::open(&late_preview)
        .unwrap()
        .set_modified(expired)
        .unwrap();

    wait_for_line(
        &log_path,
        " cache pruned part=0 expired=1 evicted=0 dirs=0\n",
    );
    wait_until_removed(&late_preview);
}

#[test]
fn preview_runner_converts_two_in_parallel() {
    let fake = ready_fake().reply(
        "messages.history",
        json!({
            "messages": [
                small_photo_msg("MSG-PAR", 1),
                small_photo_msg("MSG-PAR", 2),
            ]
        }),
    );
    let converter = FakeConverter::new().barrier(Arc::new(Barrier::new(2)));
    let dir = tempfile::tempdir().unwrap();
    let opts = preview_options(
        Arc::new(fake),
        dir.path(),
        dir.path().join("cache"),
        &converter,
    );
    let run = Run::open_with(dir, opts);
    run.chats();
    run.session.send(Action::OpenChat { chat_id: 1 });
    let dest1 = run.dir.path().join("cache/previews/MSG-PAR-1-0.jpg");
    let dest2 = run.dir.path().join("cache/previews/MSG-PAR-2-0.jpg");
    run.conversation_where("both previews finish concurrently", |view| {
        find_preview(view, 1, 0) == Some(&PreviewState::Ready(dest1.clone()))
            && find_preview(view, 2, 0) == Some(&PreviewState::Ready(dest2.clone()))
    });
    assert_eq!(converter.max_in_flight(), 2);
}

#[test]
fn cached_original_open_refreshes_mtime() {
    let fetcher = ChunkFetcher::default();
    let opener = RecordingOpener::default();
    let old = SystemTime::now() - Duration::from_secs(120);
    let (run, cached) = cached_photo_chat(&fetcher, &opener, Some(old));

    run.session.send(Action::OpenAttachment {
        message_id: 103,
        index: 0,
    });
    assert_eq!(photo_state(&run), COPYING);
    assert_eq!(photo_state(&run), AttachmentState::Opened);
    assert_eq!(opener.opened(), [cached.as_path()]);
    assert_eq!(fetcher.asked(), Vec::<String>::new());
    assert!(fs::metadata(&cached).unwrap().modified().unwrap() > old);
}

#[test]
fn search_messages_and_open_older_chat_without_logging_content() {
    let fake = ready_fake()
        .reply("messages.search", fixture("search-messages.json"))
        .reply("chats.get", fixture("chats-get.json"))
        .reply("messages.history", fixture("history-group.json"));
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("protocol.log");
    let mut opts = options(Arc::new(fake.clone()), dir.path());
    opts.log = Some(ProtocolLog::open(&log_path).unwrap());
    let run = Run::open_with(dir, opts);
    run.chats();

    run.session.send(Action::SearchMessages {
        query: "dinner".to_owned(),
        chat_id: None,
    });
    let hits = run.until("search results", |event| match event {
        Event::SearchResults {
            query,
            results,
            unsupported,
            error,
        } => {
            assert_eq!(query, "dinner");
            assert!(!unsupported);
            assert_eq!(error, None);
            Some(results)
        }
        _ => None,
    });
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].chat_title, "Alex Example");
    assert_eq!(hits[1].chat_id, 9);
    assert_eq!(hits[1].chat_title, "Jordan Example");

    // Opening hit 2's chat (id 9, outside chats.json) fetches it via chats.get and loads history.
    run.session.send(Action::OpenChat { chat_id: 9 });
    let view = run.conversation_where("older chat opened", |view| {
        view.chat_id == 9 && !view.messages.is_empty()
    });
    assert_eq!(view.title, "Brunch crew");
    assert!(view.is_group);

    run.session.close();
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("messages.search"), "method missing:\n{log}");
    for secret in [
        "dinner",
        "reservation",
        "Alex Example",
        "Jordan Example",
        "+15555550101",
        "Brunch crew",
    ] {
        assert!(
            !log.contains(secret),
            "{secret} reached protocol log:\n{log}"
        );
    }
}

#[test]
fn contacts_loading_lifecycle_over_session() {
    let mut initial_chats = fixture("chats.json");
    initial_chats["chats"][0]["contact_name"] = json!("");
    let fake = FakeImsg::new()
        .reply_once("status", fixture("status-contacts-pending.json"))
        .reply("status", fixture("status-ready.json"))
        .reply("watch.subscribe", json!({"subscription": 1}))
        .reply_once("chats.list", initial_chats)
        .reply("chats.list", fixture("chats.json"));
    let run = Run::open(Arc::new(fake));
    run.until("contacts loading starts", |event| {
        (event == Event::ContactsLoading(true)).then_some(())
    });
    let initial = run.chats();
    assert!(!initial.iter().find(|c| c.id == 1).unwrap().known_contact);
    // Refreshed chats arrive before ContactsLoading(false) so known-only lists never flash empty.
    let chats = run.chats();
    assert!(chats.iter().find(|c| c.id == 1).unwrap().known_contact);
    assert!(!chats.iter().find(|c| c.id == 4).unwrap().known_contact);
    run.until("contacts loading finishes", |event| {
        (event == Event::ContactsLoading(false)).then_some(())
    });
}

fn synthetic_history_rows(
    base: Timestamp,
    ids_range: std::ops::RangeInclusive<i64>,
) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = ids_range
        .rev()
        .map(|id| {
            let ts = base
                .checked_add(Duration::from_secs(u64::try_from(id).unwrap() * 10))
                .unwrap();
            json!({
                "id": id,
                "chat_id": 1,
                "guid": format!("MSG-SYN-{id}"),
                "sender": "+15555550101",
                "is_from_me": id % 2 == 0,
                "text": format!("synthetic message {id}"),
                "created_at": format!("{ts:.3}"),
            })
        })
        .collect();
    json!({ "messages": messages })
}

fn msg_ids(view: &ConversationView) -> Vec<i64> {
    view.messages
        .iter()
        .map(|m| match m.key {
            MessageKey::Row(id) => id,
            MessageKey::Local(_) => panic!("unexpected local row"),
        })
        .collect()
}

#[test]
fn session_anchored_open_bidirectional_paging_and_jump_to_latest() {
    let base = at("2025-01-01T12:00:00.000Z");
    let anchor_at = base.checked_add(Duration::from_mins(10)).unwrap();

    // 1. Anchor (50 rows: 11..=60), 2. Auto LoadNewer (50 rows: 60..=109),
    // 3. LoadOlder (11 rows: 1..=11), 4. LoadNewer (12 rows: 109..=120),
    // 5. JumpToLatest (3 rows: 200..=202).
    let fake = ready_fake()
        .reply_once("messages.history", synthetic_history_rows(base, 11..=60))
        .reply_once("messages.history", synthetic_history_rows(base, 60..=109))
        .reply_once("messages.history", synthetic_history_rows(base, 1..=11))
        .reply_once("messages.history", synthetic_history_rows(base, 109..=120))
        .reply_once("messages.history", synthetic_history_rows(base, 200..=202));

    let run = Run::open(Arc::new(fake.clone()));
    run.chats();

    run.session.send(Action::OpenChatAt {
        chat_id: 1,
        message_id: 60,
        at: anchor_at,
    });

    // Backward slice arrives and auto-starts forward context (loading_newer: true), then settles.
    let loading_forward = run.conversation_where("backward anchor + auto load_newer", |view| {
        view.chat_id == 1
            && view.has_newer
            && view.loading_newer
            && view.has_older
            && view.messages.len() == 50
    });
    assert_eq!(msg_ids(&loading_forward), (11..=60).collect::<Vec<_>>());

    let after_initial_forward = run.conversation_where("initial forward settled", |view| {
        view.chat_id == 1 && !view.loading_newer && view.messages.len() == 99
    });
    assert!(after_initial_forward.has_newer);
    assert!(after_initial_forward.has_older);
    assert_eq!(
        msg_ids(&after_initial_forward),
        (11..=109).collect::<Vec<_>>()
    );

    // Page older upward.
    run.session.send(Action::LoadOlder);
    let after_older = run.conversation_where("older page merged", |view| {
        !view.loading_older && view.messages.len() == 109
    });
    assert!(!after_older.has_older);
    assert!(after_older.has_newer);
    assert_eq!(msg_ids(&after_older), (1..=109).collect::<Vec<_>>());

    // Page newer downward.
    run.session.send(Action::LoadNewer);
    let after_newer = run.conversation_where("newer page merged", |view| {
        !view.loading_newer && view.messages.len() == 120
    });
    assert!(after_newer.has_newer);
    assert_eq!(msg_ids(&after_newer), (1..=120).collect::<Vec<_>>());

    // Jump to latest live tail.
    run.session.send(Action::JumpToLatest);
    let live = run.conversation_where("jumped to latest live tail", |view| {
        !view.has_newer && !view.loading_newer && view.messages.len() == 3
    });
    assert_eq!(msg_ids(&live), [200, 201, 202]);

    let history_reqs: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|req| req["method"] == "messages.history")
        .map(|req| req["params"].clone())
        .collect();
    assert_eq!(history_reqs.len(), 5, "{history_reqs:?}");
    assert!(history_reqs[0].get("start").is_none() && history_reqs[0].get("end").is_some());
    assert!(history_reqs[1].get("start").is_some() && history_reqs[1].get("end").is_some());
    assert!(history_reqs[2].get("start").is_none() && history_reqs[2].get("end").is_some());
    assert!(history_reqs[3].get("start").is_some() && history_reqs[3].get("end").is_some());
    assert!(history_reqs[4].get("start").is_none() && history_reqs[4].get("end").is_none());
}

#[test]
fn background_prefetch_warms_chat_cache_for_instant_open() {
    let fake = ready_fake()
        .reply_once("messages.history", fixture("history-direct.json"))
        .reply("messages.history", fixture("history-group.json"));
    let run = Run::open(Arc::new(fake.clone()));
    run.chats();

    run.session.send(Action::OpenChat { chat_id: 1 });
    let chat1 = run.conversation_where("chat 1 loaded", |view| {
        view.chat_id == 1 && !view.messages.is_empty()
    });
    assert_eq!(msg_ids(&chat1), [101, 102, 103]);

    run.session
        .send(Action::PrefetchChats { chat_ids: vec![2] });
    let deadline = Instant::now() + WAIT;
    while !fake
        .requests()
        .iter()
        .any(|req| req["method"] == "messages.history" && req["params"]["chat_id"] == 2)
    {
        assert!(
            Instant::now() < deadline,
            "background prefetch for chat 2 did not start within {WAIT:?}"
        );
        thread::sleep(ms(5));
    }

    run.session.send(Action::OpenChat { chat_id: 2 });
    let chat2 = run.conversation_where("chat 2 loaded", |view| {
        view.chat_id == 2 && !view.messages.is_empty()
    });
    assert_eq!(msg_ids(&chat2), [201, 202, 203, 204]);

    let history_chat_ids: Vec<i64> = fake
        .requests()
        .into_iter()
        .filter(|req| req["method"] == "messages.history")
        .filter_map(|req| req["params"]["chat_id"].as_i64())
        .collect();
    assert_eq!(history_chat_ids, [1, 2]);
}
