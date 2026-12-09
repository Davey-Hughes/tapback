//! The session's own thread. It owns the state machine and the link and carries out the state's
//! effects; actions, link events and ticks all reach it through one inbox, so the state sees one
//! input at a time, in the order they arrived.

use std::any::Any;
use std::collections::VecDeque;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};
use std::{fmt, fs};

use jiff::Timestamp;
use serde_json::Value;

use super::state::{Effect, Input, Now, State, StateConfig, Tag};
use super::{Action, Event, SeenMap, Timing};
use crate::attach::{CommandOpener, Fetcher, Opener};
use crate::config::{Mode, Platform, UiConfig, default_open_command};
use crate::dirs;
use crate::imsg::child::{CommandSpawner, Spawner, imsg_rpc_remote, local_command, ssh_command};
use crate::imsg::link::{Link, LinkError, LinkEvent, LinkExit};
use crate::log::ProtocolLog;

/// The file in the state directory that keeps which chats were seen.
const SEEN_FILE: &str = "seen.toml";

/// What a session runs with.
pub struct SessionOptions {
    /// Starts imsg, once for each link.
    pub spawner: Arc<dyn Spawner>,
    /// Copies attachments from the Mac. `None` opens them where imsg says they are, which works
    /// only when imsg runs on this machine.
    pub fetcher: Option<Arc<dyn Fetcher>>,
    pub opener: Arc<dyn Opener>,
    /// Holds `seen.toml`.
    pub state_dir: PathBuf,
    /// Holds attachments copied from the Mac.
    pub cache_dir: PathBuf,
    /// Never send, for dev runs against a real Mac.
    pub read_only: bool,
    pub log: Option<ProtocolLog>,
    pub timing: Timing,
}

impl SessionOptions {
    /// The options for running imsg as `mode` says, with the user's directories and the default
    /// timing.
    ///
    /// # Errors
    /// Fails when the state or cache directory cannot be found, as when `HOME` is unset.
    pub fn for_mode(
        mode: &Mode,
        ui: &UiConfig,
        platform: Platform,
        read_only: bool,
        log: Option<ProtocolLog>,
    ) -> io::Result<Self> {
        Ok(Self {
            spawner: Arc::new(spawner_for(mode)),
            fetcher: None,
            opener: Arc::new(opener_for(ui, platform)),
            state_dir: dirs::state_dir()?,
            cache_dir: dirs::cache_dir()?,
            read_only,
            log,
            timing: Timing::default(),
        })
    }
}

fn spawner_for(mode: &Mode) -> CommandSpawner {
    match mode {
        Mode::Local { imsg } => local_command(imsg),
        Mode::Ssh { host, imsg_path } => ssh_command(host, &imsg_rpc_remote(imsg_path)),
    }
}

fn opener_for(ui: &UiConfig, platform: Platform) -> CommandOpener {
    let command = ui
        .open_command
        .clone()
        .unwrap_or_else(|| default_open_command(platform).to_owned());
    CommandOpener(command)
}

/// A running session: actions in, events out, with the state machine and the link on a thread of
/// their own. Dropping it closes it.
pub struct Session {
    inbox: Sender<Msg>,
    events: Mutex<Receiver<Event>>,
    /// The session's thread, until `close` has joined it.
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Session {
    /// Starts the session and returns at once. imsg starts on the session's thread, so a failure
    /// to start it arrives as an event.
    #[must_use]
    pub fn open(options: SessionOptions) -> Self {
        let (inbox, inbox_rx) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let thread = thread::spawn({
            let inbox = inbox.clone();
            move || run(options, inbox, &inbox_rx, &events_tx)
        });
        Self {
            inbox,
            events: Mutex::new(events),
            thread: Mutex::new(Some(thread)),
        }
    }

    /// Queues an action and returns at once. Once the session has ended it is dropped.
    pub fn send(&self, action: Action) {
        // Fails only once the session's thread has gone, when nothing is left to act.
        let _ = self.inbox.send(Msg::Action(action));
    }

    /// Blocks until the session has an event. `None` once the last one, `Ended`, has been read.
    pub fn next_event(&self) -> Option<Event> {
        lock(&self.events).recv().ok()
    }

    /// Ends the session and returns once its link and imsg are gone. The last event is then
    /// `Ended { fatal: None }`, unless the session had already ended. Calling it again does
    /// nothing.
    pub fn close(&self) {
        // Held across the join, so a second caller returns only once the session has ended.
        let mut thread = lock(&self.thread);
        if let Some(thread) = thread.take() {
            // Fails only when the thread has already ended, after a panic it reported itself.
            let _ = self.inbox.send(Msg::Close);
            // `run` catches panics, so the join has nothing to report.
            let _ = thread.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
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

/// What reaches the session's thread.
// Each message is moved once through the inbox and matched, never stored in bulk, so boxing the
// link event would add an allocation per message for nothing.
#[allow(clippy::large_enum_variant)]
enum Msg {
    Action(Action),
    /// An event of the link started as `generation`.
    Link {
        generation: u64,
        event: LinkEvent<Tag>,
    },
    Tick,
    Close,
}

/// The session's thread. A panic in the state or the runner still ends the session with an event,
/// rather than leave a window waiting on events that will never come.
fn run(
    options: SessionOptions,
    inbox: Sender<Msg>,
    inbox_rx: &Receiver<Msg>,
    events: &Sender<Event>,
) {
    let log = options.log.clone();
    let ran = panic::catch_unwind(AssertUnwindSafe(|| {
        // The ticker stops when this sender drops, on the way out or in an unwind.
        let (_stop_ticker, stop) = mpsc::channel::<()>();
        let tick = options.timing.tick;
        let ticks = inbox.clone();
        thread::spawn(move || tick_every(tick, &ticks, &stop));
        let mut core = Core::new(options, inbox, events.clone());
        core.start();
        while let Ok(msg) = inbox_rx.recv() {
            if !core.receive(msg) {
                break;
            }
        }
    }));
    let fatal = ran.err().map(|payload| panic_message(&*payload));
    if fatal.is_some() {
        // The message itself could quote anything, so the log only marks the panic.
        note(log.as_ref(), format_args!("session panicked"));
    }
    // Fails only when the session was dropped, when nobody is left to tell.
    let _ = events.send(Event::Ended { fatal });
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "the session thread panicked".to_owned())
}

/// Sends a tick every `period` until the sender of `stop` drops.
fn tick_every(period: Duration, inbox: &Sender<Msg>, stop: &Receiver<()>) {
    while stop.recv_timeout(period) == Err(RecvTimeoutError::Timeout) {
        if inbox.send(Msg::Tick).is_err() {
            return;
        }
    }
}

fn now() -> Now {
    Now {
        mono: Instant::now(),
        wall: Timestamp::now(),
    }
}

/// The state, the link, and what carries out the state's effects.
struct Core {
    state: State,
    spawner: Arc<dyn Spawner>,
    opener: Arc<dyn Opener>,
    log: Option<ProtocolLog>,
    events: Sender<Event>,
    /// Cloned into each link's sink.
    inbox: Sender<Msg>,
    link: Option<Link<Tag>>,
    /// The link whose events reach the state. Every start and every stop moves it on, so nothing
    /// a stopped link says, its late `Ended` included, reaches the state.
    generation: u64,
    /// Threads closing links the session let go of.
    closing: Vec<JoinHandle<()>>,
    seen_path: PathBuf,
    /// The seen file's modification time when it was last read, or why it could not be.
    seen_stamp: Result<SystemTime, io::ErrorKind>,
    /// Inputs that carrying out effects gave rise to, handled before the next message.
    follow_ups: VecDeque<Input>,
}

impl Core {
    fn new(options: SessionOptions, inbox: Sender<Msg>, events: Sender<Event>) -> Self {
        let SessionOptions {
            spawner,
            fetcher,
            opener,
            state_dir,
            cache_dir: _,
            read_only,
            log,
            timing,
        } = options;
        let seen_path = state_dir.join(SEEN_FILE);
        // Stamped before the read: a save in between then shows as a change and is read again.
        let seen_stamp = stamp(&seen_path);
        let seen = read_seen(&seen_path, log.as_ref()).unwrap_or_default();
        let state = State::new(StateConfig {
            timing,
            read_only,
            remote: fetcher.is_some(),
            seen,
        });
        Self {
            state,
            spawner,
            opener,
            log,
            events,
            inbox,
            link: None,
            generation: 0,
            closing: Vec::new(),
            seen_path,
            seen_stamp,
            follow_ups: VecDeque::new(),
        }
    }

    fn start(&mut self) {
        let effects = self.state.start(now());
        self.carry_out(effects);
        self.settle();
    }

    /// Handles one message; `false` once the session is to end.
    fn receive(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Close => return false,
            Msg::Action(action) => self.feed(Input::Action(action)),
            Msg::Link { generation, event } => {
                if generation != self.generation {
                    return true;
                }
                if matches!(event, LinkEvent::Ended { .. })
                    && let Some(link) = self.link.take()
                {
                    self.close_aside(link);
                }
                self.feed(Input::Link(event));
            }
            Msg::Tick => {
                self.feed(Input::Tick);
                if let Some(seen) = self.seen_changed() {
                    self.feed(Input::SeenChanged(seen));
                }
            }
        }
        true
    }

    fn feed(&mut self, input: Input) {
        self.follow_ups.push_back(input);
        self.settle();
    }

    /// Hands the state every follow-up, including those its effects add on the way.
    fn settle(&mut self) {
        while let Some(input) = self.follow_ups.pop_front() {
            let effects = self.state.handle(input, now());
            self.carry_out(effects);
        }
    }

    fn carry_out(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Request {
                    method,
                    params,
                    tag,
                } => self.request(method, params, tag),
                Effect::Emit(event) => {
                    // Fails only once the session was dropped, when nobody is left to tell.
                    let _ = self.events.send(event);
                }
                Effect::StartLink => self.start_link(),
                Effect::StopLink => self.stop_link(),
                Effect::WriteSeen(seen) => self.write_seen(&seen),
                // A job names no file yet, so there is nothing to copy.
                Effect::Fetch(_) => {}
                Effect::Open(path) => self.open(&path),
            }
        }
    }

    /// Sends on the link. A request no link takes still gets exactly one answer, `RequestFailed`,
    /// so nothing in the state waits on it forever.
    fn request(&mut self, method: &'static str, params: Option<Value>, tag: Tag) {
        let sent = match self.link.as_mut() {
            Some(link) => link.request(method, params, tag),
            None => Err(LinkError::Closed),
        };
        if let Err(error) = sent {
            note(
                self.log.as_ref(),
                format_args!("-> {method} not sent {error:?}"),
            );
            self.follow_ups
                .push_back(Input::RequestFailed { tag, error });
        }
    }

    fn start_link(&mut self) {
        if let Some(old) = self.link.take() {
            self.close_aside(old);
        }
        self.generation += 1;
        let sink = link_sink(self.inbox.clone(), self.generation);
        match Link::start(&*self.spawner, sink, self.log.clone()) {
            Ok(link) => {
                self.link = Some(link);
                self.follow_ups.push_back(Input::LinkStarted);
            }
            Err(e) => {
                // The failed start dropped its sink, which reported an end for a link that never
                // ran; moving on makes that end stale.
                self.generation += 1;
                note(
                    self.log.as_ref(),
                    format_args!("link not started {:?}", e.kind()),
                );
                self.follow_ups.push_back(Input::SpawnFailed {
                    not_found: e.kind() == io::ErrorKind::NotFound,
                });
            }
        }
    }

    fn stop_link(&mut self) {
        self.generation += 1;
        if let Some(link) = self.link.take() {
            self.close_aside(link);
        }
    }

    /// Closes a link on a thread of its own: `close` can wait out the link's close grace for
    /// imsg to drain, and the session keeps answering meanwhile.
    fn close_aside(&mut self, link: Link<Tag>) {
        self.closing.retain(|closing| !closing.is_finished());
        self.closing.push(thread::spawn(move || link.close()));
    }

    fn write_seen(&self, seen: &SeenMap) {
        if let Err(e) = seen.save(&self.seen_path) {
            // The dot still clears in this window; the next save that works tells the others.
            note(
                self.log.as_ref(),
                format_args!("seen not saved {:?}", e.kind()),
            );
        }
    }

    /// The seen map on disk, when the file changed since it was last read. The session's own
    /// saves come back this way too, and merging them changes nothing.
    fn seen_changed(&mut self) -> Option<SeenMap> {
        let stamp = stamp(&self.seen_path);
        if stamp == self.seen_stamp {
            return None;
        }
        self.seen_stamp = stamp;
        read_seen(&self.seen_path, self.log.as_ref())
    }

    fn open(&self, path: &Path) {
        if let Err(e) = self.opener.open(path) {
            note(
                self.log.as_ref(),
                format_args!("open failed {:?}", e.kind()),
            );
        }
    }
}

impl Drop for Core {
    /// Closes the link here rather than aside, and waits for the links closing aside, so no child
    /// outlives the session's last event, even after a panic.
    fn drop(&mut self) {
        if let Some(link) = self.link.take() {
            link.close();
        }
        for closing in self.closing.drain(..) {
            // A close that panicked has nothing left to report.
            let _ = closing.join();
        }
    }
}

/// The seen map on disk, or `None` when it cannot be read. The session runs on without it, so a
/// failure only costs a log line, by error kind alone since the error can name the path. A missing
/// file is a first run, or no window has saved yet, which needs no line.
fn read_seen(path: &Path, log: Option<&ProtocolLog>) -> Option<SeenMap> {
    match SeenMap::read(path) {
        Ok(seen) => Some(seen),
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                note(log, format_args!("seen not read {:?}", e.kind()));
            }
            None
        }
    }
}

fn stamp(path: &Path) -> Result<SystemTime, io::ErrorKind> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map_err(|e| e.kind())
}

/// The sink of the link started as `generation`. The inbox is unbounded, so the link's reader
/// never waits on the session's thread, as `Link::start` requires.
fn link_sink(inbox: Sender<Msg>, generation: u64) -> Arc<dyn Fn(LinkEvent<Tag>) + Send + Sync> {
    let sink = LinkSink {
        inbox,
        generation,
        ended: AtomicBool::new(false),
    };
    Arc::new(move |event| sink.forward(event))
}

/// Forwards one link's events, tagged with its generation. The state counts on an `Ended` from
/// every link it started, so a sink dropped without having sent one, as when the link's reader
/// panics, sends one itself.
struct LinkSink {
    inbox: Sender<Msg>,
    generation: u64,
    ended: AtomicBool,
}

impl LinkSink {
    fn forward(&self, event: LinkEvent<Tag>) {
        if matches!(event, LinkEvent::Ended { .. }) {
            self.ended.store(true, Ordering::Relaxed);
        }
        // Fails only once the session's thread has gone, when nothing waits for the event.
        let _ = self.inbox.send(Msg::Link {
            generation: self.generation,
            event,
        });
    }
}

impl Drop for LinkSink {
    fn drop(&mut self) {
        if !*self.ended.get_mut() {
            // `Signal`: the session kills the child when it closes the link this ends.
            self.forward(LinkEvent::Ended {
                exit: LinkExit::Signal,
                stderr_tail: Vec::new(),
                unanswered: Vec::new(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::imsg::types::Notification;
    use crate::session::LinkState;
    use crate::test_support::{FakeImsg, fixture};

    const WAIT: Duration = Duration::from_secs(10);

    struct NoOpener;

    impl Opener for NoOpener {
        fn open(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }
    }

    fn ended(msg: &Msg) -> Option<u64> {
        match msg {
            Msg::Link {
                generation,
                event: LinkEvent::Ended { .. },
            } => Some(*generation),
            _ => None,
        }
    }

    #[test]
    fn a_sink_dropped_before_the_end_sends_one() {
        let (inbox, rx) = mpsc::channel();
        let sink = link_sink(inbox, 7);
        sink(LinkEvent::Notification(Notification::Other(
            "synthetic".to_owned(),
        )));
        drop(sink);
        let got: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(got.len(), 2);
        assert!(matches!(
            got[0],
            Msg::Link {
                generation: 7,
                event: LinkEvent::Notification(_)
            }
        ));
        assert_eq!(ended(&got[1]), Some(7));
    }

    #[test]
    fn a_sink_that_sent_the_end_sends_no_other() {
        let (inbox, rx) = mpsc::channel();
        let sink = link_sink(inbox, 3);
        sink(LinkEvent::Ended {
            exit: LinkExit::Clean,
            stderr_tail: Vec::new(),
            unanswered: Vec::new(),
        });
        drop(sink);
        let ends: Vec<Option<u64>> = rx.try_iter().map(|msg| ended(&msg)).collect();
        assert_eq!(ends, [Some(3)]);
    }

    #[test]
    fn a_stopped_links_events_never_reach_the_state() {
        let fake = FakeImsg::new()
            .error_once(
                "status",
                json!({"code": -32603, "message": "synthetic failure"}),
            )
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"));
        let dir = tempfile::tempdir().unwrap();
        let options = SessionOptions {
            spawner: Arc::new(fake.clone()),
            fetcher: None,
            opener: Arc::new(NoOpener),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing {
                backoff_start: Duration::ZERO,
                ..Timing::default()
            },
        };
        let (inbox_tx, inbox) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let next = || inbox.recv_timeout(WAIT).expect("no message from the link");
        let mut core = Core::new(options, inbox_tx, events_tx);
        core.start();
        let first = core.generation;

        // The refused status stops the first link.
        assert!(core.receive(next()));
        assert_ne!(core.generation, first, "stopping moves the generation on");
        // Its end is held back until a new link runs, as a slow close would deliver it.
        let stale = next();
        assert_eq!(ended(&stale), Some(first));
        assert!(core.receive(Msg::Tick));
        assert_eq!(fake.spawns(), 2);
        assert!(core.receive(stale));
        // The new link's status, subscribe and list answers.
        for _ in 0..3 {
            assert!(core.receive(next()));
        }

        let got: Vec<Event> = events.try_iter().collect();
        assert_eq!(
            got[..3],
            [
                Event::Link(LinkState::Connecting),
                Event::Link(LinkState::Reconnecting {
                    attempt: 1,
                    retry_in: Duration::ZERO
                }),
                Event::Link(LinkState::Connected),
            ]
        );
        assert!(matches!(got[3], Event::Chats(_)), "{:?}", got[3]);
        assert_eq!(got.len(), 4, "{got:?}");
    }

    #[test]
    fn the_mode_picks_the_command_and_the_opener() {
        let ssh = Mode::Ssh {
            host: "mac".to_owned(),
            imsg_path: "/opt/my imsg".to_owned(),
        };
        assert_eq!(
            spawner_for(&ssh),
            ssh_command("mac", &imsg_rpc_remote("/opt/my imsg"))
        );
        let local = Mode::Local {
            imsg: PathBuf::from("/usr/local/bin/imsg"),
        };
        assert_eq!(
            spawner_for(&local),
            local_command(Path::new("/usr/local/bin/imsg"))
        );
        assert_eq!(
            opener_for(&UiConfig::default(), Platform::Other),
            CommandOpener("xdg-open".to_owned())
        );
        let ui = UiConfig {
            open_command: Some("synthetic-viewer".to_owned()),
            ..UiConfig::default()
        };
        assert_eq!(
            opener_for(&ui, Platform::MacOs),
            CommandOpener("synthetic-viewer".to_owned())
        );
    }
}
