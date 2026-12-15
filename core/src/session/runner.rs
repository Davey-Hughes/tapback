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
use super::views::{FetchJob, FetchOutcome, PreviewJob, PreviewOutcome, StageJob, StageOutcome};
use super::{Action, Event, PreviewSettings, SeenMap, Timing};
use crate::attach::{
    AttachError, CommandOpener, Fetcher, Opener, SshFetcher, WindowsOpener, fetch_into,
};
use crate::cache;
use crate::config::{CacheConfig, Config, Mode, Platform, UiConfig, default_open_command};
use crate::dirs;
use crate::imsg::child::{CommandSpawner, Spawner, imsg_rpc_remote, local_command, ssh_command};
use crate::imsg::link::{Link, LinkError, LinkEvent, LinkExit};
use crate::log::ProtocolLog;
use crate::preview::{LocalPreviewConverter, PreviewConverter, SshPreviewConverter, preview_into};
use crate::stage::{FileStager, LocalFileStager, SshFileStager, StagedFile};

/// The file in the state directory that keeps which chats were seen.
const SEEN_FILE: &str = "seen.toml";
/// How often a copy reports its progress at most. A window redraws for each report, so a copy
/// reporting every chunk would flood it.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
/// Maximum concurrent attachment fetches so opening many files at once cannot spawn unbounded
/// threads or ssh processes.
const MAX_CONCURRENT_FETCHES: usize = 4;
/// Maximum concurrent outgoing file uploads so staging many attachments cannot spawn unbounded
/// ssh processes.
const MAX_CONCURRENT_UPLOADS: usize = 2;

/// Inline photo preview conversion settings for a session.
pub struct PreviewOptions {
    /// Converts a photo into a cached JPEG preview.
    pub converter: Arc<dyn PreviewConverter>,
    /// Largest original photo size, in bytes, that auto-prefetches without a click.
    pub prefetch_max_bytes: u64,
}

/// What a session runs with.
pub struct SessionOptions {
    /// Starts imsg, once for each link.
    pub spawner: Arc<dyn Spawner>,
    /// Copies attachments from the Mac. `None` opens them where imsg says they are, which works
    /// only when imsg runs on this machine. Having one is also what tells the session that imsg
    /// runs behind ssh.
    pub fetcher: Option<Arc<dyn Fetcher>>,
    pub opener: Arc<dyn Opener>,
    /// Stages local files for `imsg`'s `send` RPC and cleans up remote temporary copies.
    pub stager: Arc<dyn FileStager>,
    /// Holds `seen.toml`.
    pub state_dir: PathBuf,
    /// Holds attachments and previews copied from the Mac.
    pub cache_dir: PathBuf,
    /// Never send, for dev runs against a real Mac.
    pub read_only: bool,
    pub log: Option<ProtocolLog>,
    pub timing: Timing,
    /// Inline photo preview conversion options, or `None` when inline previews are disabled.
    pub previews: Option<PreviewOptions>,
    /// Age and size limits enforced when pruning the cache.
    pub cache: CacheConfig,
}

impl SessionOptions {
    /// The options for running imsg as `mode` says, with the user's directories and the default
    /// timing.
    ///
    /// # Errors
    /// Fails when the state or cache directory cannot be found, as when `HOME` is unset.
    pub fn for_mode(
        mode: &Mode,
        config: &Config,
        platform: Platform,
        read_only: bool,
        log: Option<ProtocolLog>,
        inline_photos: bool,
    ) -> io::Result<Self> {
        Ok(Self {
            spawner: Arc::new(spawner_for(mode)),
            fetcher: fetcher_for(mode).map(|fetcher| Arc::new(fetcher) as Arc<dyn Fetcher>),
            opener: opener_for(&config.ui, platform).into_arc(),
            stager: stager_kind_for(mode).into_arc(),
            state_dir: dirs::state_dir()?,
            cache_dir: dirs::cache_dir()?,
            read_only,
            log,
            timing: Timing::default(),
            previews: inline_photos.then(|| PreviewOptions {
                converter: converter_kind_for(mode).into_arc(),
                prefetch_max_bytes: config.photos.prefetch_max_mb.saturating_mul(1024 * 1024),
            }),
            cache: config.cache.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConverterKind {
    Local(LocalPreviewConverter),
    Ssh(SshPreviewConverter),
}

impl ConverterKind {
    fn into_arc(self) -> Arc<dyn PreviewConverter> {
        match self {
            Self::Local(converter) => Arc::new(converter),
            Self::Ssh(converter) => Arc::new(converter),
        }
    }
}

fn converter_kind_for(mode: &Mode) -> ConverterKind {
    match mode {
        Mode::Local { .. } => ConverterKind::Local(LocalPreviewConverter),
        Mode::Ssh { host, .. } => ConverterKind::Ssh(SshPreviewConverter::new(host)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StagerKind {
    Local(LocalFileStager),
    Ssh(SshFileStager),
}

impl StagerKind {
    fn into_arc(self) -> Arc<dyn FileStager> {
        match self {
            Self::Local(stager) => Arc::new(stager),
            Self::Ssh(stager) => Arc::new(stager),
        }
    }
}

fn stager_kind_for(mode: &Mode) -> StagerKind {
    match mode {
        Mode::Local { .. } => StagerKind::Local(LocalFileStager),
        Mode::Ssh { host, .. } => StagerKind::Ssh(SshFileStager::new(host)),
    }
}

fn spawner_for(mode: &Mode) -> CommandSpawner {
    match mode {
        Mode::Local { imsg } => local_command(imsg),
        Mode::Ssh { host, imsg_path } => ssh_command(host, &imsg_rpc_remote(imsg_path)),
    }
}

/// The copier only ssh mode has: locally, imsg's paths are on this machine already. Its presence
/// is also how the state knows imsg runs behind ssh.
fn fetcher_for(mode: &Mode) -> Option<SshFetcher> {
    match mode {
        Mode::Local { .. } => None,
        Mode::Ssh { host, .. } => Some(SshFetcher::new(host)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenerKind {
    Command(CommandOpener),
    WindowsDefault(WindowsOpener),
}

impl OpenerKind {
    fn into_arc(self) -> Arc<dyn Opener> {
        match self {
            Self::Command(opener) => Arc::new(opener),
            Self::WindowsDefault(opener) => Arc::new(opener),
        }
    }
}

fn opener_for(ui: &UiConfig, platform: Platform) -> OpenerKind {
    if let Some(command) = &ui.open_command {
        return OpenerKind::Command(CommandOpener(command.clone()));
    }
    match platform {
        Platform::Windows => OpenerKind::WindowsDefault(WindowsOpener),
        Platform::MacOs | Platform::Other => {
            OpenerKind::Command(CommandOpener(default_open_command(platform).to_owned()))
        }
    }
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
    /// How far a copy has come, from the copy's thread.
    FetchProgress {
        message_id: i64,
        index: usize,
        done: u64,
    },
    /// How a copy ended, from the copy's thread.
    Fetched(FetchOutcome),
    /// How converting a photo preview ended, from the converter's thread.
    Previewed(PreviewOutcome),
    /// How staging an outgoing file ended, from an upload worker thread.
    Staged(StageOutcome),
    /// The background pruner removed expired or evicted files from the cache.
    CachePruned,
    Close,
}

/// Signals a background thread to stop and joins it on drop, including during an unwind.
struct StopOnDrop {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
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
        // The ticker and pruner stop and are joined when these guards drop, on exit or unwind.
        let (stop_ticker_tx, stop_ticker) = mpsc::channel::<()>();
        let tick = options.timing.tick;
        let ticks = inbox.clone();
        let _ticker = StopOnDrop {
            stop: Some(stop_ticker_tx),
            thread: Some(thread::spawn(move || {
                tick_every(tick, &ticks, &stop_ticker);
            })),
        };

        let (stop_pruner_tx, stop_pruner) = mpsc::channel::<()>();
        let prune_interval = options.timing.prune_interval;
        let cache_dir = options.cache_dir.clone();
        let cache_config = options.cache.clone();
        let prune_log = log.clone();
        let prune_inbox = inbox.clone();
        let _pruner = StopOnDrop {
            stop: Some(stop_pruner_tx),
            thread: Some(thread::spawn(move || {
                prune_every(
                    &cache_dir,
                    &cache_config,
                    prune_interval,
                    prune_log.as_ref(),
                    &prune_inbox,
                    &stop_pruner,
                );
            })),
        };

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

/// Whether a copy's progress is due for a report at `now`, given the `last` one; moves `last` on
/// when it is.
fn progress_due(last: &mut Instant, now: Instant) -> bool {
    if now.duration_since(*last) < PROGRESS_EVERY {
        return false;
    }
    *last = now;
    true
}

/// Sends a tick every `period` until the sender of `stop` drops.
fn tick_every(period: Duration, inbox: &Sender<Msg>, stop: &Receiver<()>) {
    while stop.recv_timeout(period) == Err(RecvTimeoutError::Timeout) {
        if inbox.send(Msg::Tick).is_err() {
            return;
        }
    }
}

/// Prunes the cache immediately at startup and then every `period` until the sender of `stop`
/// drops.
fn prune_every(
    cache_dir: &Path,
    config: &CacheConfig,
    period: Duration,
    log: Option<&ProtocolLog>,
    inbox: &Sender<Msg>,
    stop: &Receiver<()>,
) {
    loop {
        let report = cache::prune(cache_dir, config, SystemTime::now());
        note(
            log,
            format_args!(
                "cache pruned part={} expired={} evicted={} dirs={}",
                report.part_removed,
                report.expired_removed,
                report.evicted_removed,
                report.dirs_removed,
            ),
        );
        if report.expired_removed > 0 || report.evicted_removed > 0 {
            let _ = inbox.send(Msg::CachePruned);
        }
        if stop.recv_timeout(period) != Err(RecvTimeoutError::Timeout) {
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
    fetcher: Option<Arc<dyn Fetcher>>,
    converter: Option<Arc<dyn PreviewConverter>>,
    opener: Arc<dyn Opener>,
    stager: Arc<dyn FileStager>,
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
    /// The seen file's metadata stamp when it was last read, or why it could not be.
    seen_stamp: Result<FileStamp, io::ErrorKind>,
    /// Concurrent attachment fetch count and waiting queue.
    fetches_in_flight: usize,
    fetch_queue: VecDeque<FetchJob>,
    /// Concurrent attachment upload count and waiting queue.
    uploads_in_flight: usize,
    upload_queue: VecDeque<StageJob>,
    /// Best-effort remote temp-dir cleanup threads.
    cleanups: Vec<JoinHandle<()>>,
    /// Inputs that carrying out effects gave rise to, handled before the next message.
    follow_ups: VecDeque<Input>,
}

impl Core {
    fn new(options: SessionOptions, inbox: Sender<Msg>, events: Sender<Event>) -> Self {
        let SessionOptions {
            spawner,
            fetcher,
            opener,
            stager,
            state_dir,
            cache_dir,
            read_only,
            log,
            timing,
            previews,
            cache: _,
        } = options;
        let (converter, preview_settings) = match previews {
            Some(previews) => (
                Some(previews.converter),
                Some(PreviewSettings {
                    prefetch_max_bytes: previews.prefetch_max_bytes,
                }),
            ),
            None => (None, None),
        };
        let seen_path = state_dir.join(SEEN_FILE);
        // Stamped before the read: a save in between then shows as a change and is read again.
        let seen_stamp = stamp(&seen_path);
        let seen = read_seen(&seen_path, log.as_ref()).unwrap_or_default();
        let state = State::new(StateConfig {
            timing,
            read_only,
            remote: fetcher.is_some(),
            cache_dir,
            seen,
            previews: preview_settings,
        });
        Self {
            state,
            spawner,
            fetcher,
            converter,
            opener,
            stager,
            log,
            events,
            inbox,
            link: None,
            generation: 0,
            closing: Vec::new(),
            seen_path,
            seen_stamp,
            fetches_in_flight: 0,
            fetch_queue: VecDeque::new(),
            uploads_in_flight: 0,
            upload_queue: VecDeque::new(),
            cleanups: Vec::new(),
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
            Msg::Action(action) => {
                if let Action::LoadPreview { message_id, index } = action
                    && self
                        .state
                        .ready_preview_path(message_id, index)
                        .is_some_and(|path| !path.is_file())
                {
                    self.feed(Input::PreviewsEvicted(vec![(message_id, index)]));
                }
                self.feed(Input::Action(action));
            }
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
            Msg::FetchProgress {
                message_id,
                index,
                done,
            } => self.feed(Input::FetchProgress {
                message_id,
                index,
                done,
            }),
            Msg::Fetched(outcome) => {
                self.fetches_in_flight = self.fetches_in_flight.saturating_sub(1);
                self.pump_fetches();
                self.feed(Input::Fetch(outcome));
            }
            Msg::Previewed(outcome) => self.feed(Input::Preview(outcome)),
            Msg::Staged(outcome) => {
                self.uploads_in_flight = self.uploads_in_flight.saturating_sub(1);
                self.pump_uploads();
                self.feed(Input::Staged(outcome));
            }
            Msg::CachePruned => {
                let evicted: Vec<(i64, usize)> = self
                    .state
                    .ready_preview_paths()
                    .into_iter()
                    .filter(|(_, path)| !path.is_file())
                    .map(|(key, _)| key)
                    .collect();
                if !evicted.is_empty() {
                    self.feed(Input::PreviewsEvicted(evicted));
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
                Effect::Fetch(job) => self.fetch(job),
                Effect::Open {
                    message_id,
                    index,
                    path,
                } => self.open(message_id, index, &path),
                Effect::ConvertPreview(job) => self.convert_preview(job),
                Effect::StageUpload(job) => self.stage_upload(job),
                Effect::CleanupStaged(staged) => self.cleanup_staged(staged),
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

    fn open(&mut self, message_id: i64, index: usize, path: &Path) {
        let result = self.opener.open(path).map_err(|e| {
            // By kind alone: the error's text can name the file.
            note(
                self.log.as_ref(),
                format_args!("open failed {:?}", e.kind()),
            );
            e.to_string()
        });
        self.follow_ups.push_back(Input::Opened {
            message_id,
            index,
            result,
        });
    }

    /// Copies an attachment on a thread of its own, bounded to `MAX_CONCURRENT_FETCHES` in flight
    /// at once. The thread is not joined when the session closes: ssh's timeouts end a copy from a
    /// Mac that stopped answering, and its outcome then finds no session to tell.
    fn fetch(&mut self, job: FetchJob) {
        let outcome = |message_id, index, result| {
            Input::Fetch(FetchOutcome {
                message_id,
                index,
                result,
            })
        };
        // A copy is renamed into place only once whole, so a file there is one an earlier open
        // or another window finished.
        if job.dest.is_file() {
            cache::touch(&job.dest);
            self.follow_ups
                .push_back(outcome(job.message_id, job.index, Ok(job.dest)));
            return;
        }
        let Some(fetcher) = self.fetcher.clone() else {
            // The state copies only in ssh mode, which is what a fetcher stands for.
            self.follow_ups.push_back(outcome(
                job.message_id,
                job.index,
                Err(AttachError::Fetch(
                    "nothing copies from the Mac in local mode".to_owned(),
                )),
            ));
            return;
        };
        if self.fetches_in_flight >= MAX_CONCURRENT_FETCHES {
            self.fetch_queue.push_back(job);
            return;
        }
        self.spawn_fetch(fetcher, job);
    }

    fn pump_fetches(&mut self) {
        while self.fetches_in_flight < MAX_CONCURRENT_FETCHES {
            let Some(job) = self.fetch_queue.pop_front() else {
                break;
            };
            self.fetch(job);
        }
    }

    fn spawn_fetch(&mut self, fetcher: Arc<dyn Fetcher>, job: FetchJob) {
        let FetchJob {
            message_id,
            index,
            remote,
            dest,
        } = job;
        self.fetches_in_flight += 1;
        let inbox = self.inbox.clone();
        let log = self.log.clone();
        thread::spawn(move || {
            // The state has shown 0 bytes already, so the first report waits its turn too.
            let mut last = Instant::now();
            let mut progress = |done: u64| {
                if progress_due(&mut last, Instant::now()) {
                    // Fails only once the session has gone, when nobody waits for the copy.
                    let _ = inbox.send(Msg::FetchProgress {
                        message_id,
                        index,
                        done,
                    });
                }
            };
            // A panicking copier still owes the state an outcome: without one the attachment
            // stays in flight, and opening it again is ignored for the rest of the session.
            let copied = panic::catch_unwind(AssertUnwindSafe(|| {
                fetch_into(&*fetcher, &remote, &dest, &mut progress)
            }))
            .unwrap_or_else(|_| Err(io::Error::other("the copy panicked")));
            let result = copied.map(|()| dest).map_err(|e| {
                // By kind alone: the error's text can name the file.
                note(log.as_ref(), format_args!("fetch failed {:?}", e.kind()));
                AttachError::Fetch(e.to_string())
            });
            let _ = inbox.send(Msg::Fetched(FetchOutcome {
                message_id,
                index,
                result,
            }));
        });
    }

    /// Converts a photo preview on a thread of its own so `sips` or ssh never blocks the session.
    /// Existing previews skip conversion and refresh their cache mtime in place.
    fn convert_preview(&mut self, job: PreviewJob) {
        let PreviewJob {
            message_id,
            index,
            remote,
            dest,
        } = job;
        let outcome = |result| {
            Input::Preview(PreviewOutcome {
                message_id,
                index,
                result,
            })
        };
        // Previews are renamed into place only once whole, so an existing file is already whole.
        if dest.is_file() {
            cache::touch(&dest);
            self.follow_ups.push_back(outcome(Ok(dest)));
            return;
        }
        let Some(converter) = self.converter.clone() else {
            self.follow_ups.push_back(outcome(Err(
                "preview converter is not configured".to_owned()
            )));
            return;
        };
        let inbox = self.inbox.clone();
        let log = self.log.clone();
        thread::spawn(move || {
            // A panicking converter still owes the state an outcome: without one the concurrency
            // slot stays occupied for the rest of the session.
            let saved = panic::catch_unwind(AssertUnwindSafe(|| {
                preview_into(&*converter, &remote, &dest)
            }))
            .unwrap_or_else(|_| Err(io::Error::other("preview conversion panicked")));
            let result = saved.map(|()| dest).map_err(|e| {
                // By kind alone: the error's text can name the file.
                note(log.as_ref(), format_args!("preview failed {:?}", e.kind()));
                e.to_string()
            });
            let _ = inbox.send(Msg::Previewed(PreviewOutcome {
                message_id,
                index,
                result,
            }));
        });
    }

    /// Stages a local file on a bounded worker pool (`MAX_CONCURRENT_UPLOADS`) so SSH uploads
    /// never block the session thread or spawn unbounded ssh processes.
    fn stage_upload(&mut self, job: StageJob) {
        if self.uploads_in_flight >= MAX_CONCURRENT_UPLOADS {
            self.upload_queue.push_back(job);
            return;
        }
        self.spawn_upload(job);
    }

    fn pump_uploads(&mut self) {
        while self.uploads_in_flight < MAX_CONCURRENT_UPLOADS {
            let Some(job) = self.upload_queue.pop_front() else {
                break;
            };
            self.spawn_upload(job);
        }
    }

    fn spawn_upload(&mut self, job: StageJob) {
        self.uploads_in_flight += 1;
        let stager = Arc::clone(&self.stager);
        let inbox = self.inbox.clone();
        let log = self.log.clone();
        thread::spawn(move || {
            let uploaded = panic::catch_unwind(AssertUnwindSafe(|| stager.stage(&job.path)))
                .unwrap_or_else(|_| Err(io::Error::other("upload staging panicked")));
            let result = uploaded.map_err(|e| {
                // By kind alone: the error's text can name the local or remote path.
                note(log.as_ref(), format_args!("stage failed {:?}", e.kind()));
                e.to_string()
            });
            if let Err(mpsc::SendError(Msg::Staged(StageOutcome {
                result: Ok(staged_file),
                ..
            }))) = inbox.send(Msg::Staged(StageOutcome {
                local: job.local,
                result,
            })) && staged_file.cleanup_dir.is_some()
            {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| stager.cleanup(&staged_file)));
            }
        });
    }

    /// Removes a remote temporary upload directory on a background thread.
    fn cleanup_staged(&mut self, uploaded: StagedFile) {
        if uploaded.cleanup_dir.is_none() {
            return;
        }
        self.cleanups.retain(|handle| !handle.is_finished());
        let stager = Arc::clone(&self.stager);
        self.cleanups.push(thread::spawn(move || {
            let _ = panic::catch_unwind(AssertUnwindSafe(|| stager.cleanup(&uploaded)));
        }));
    }
}

impl Drop for Core {
    /// Closes the link here rather than aside, and waits for the links closing aside and any
    /// pending upload cleanups, so no link's child or remote temp dir outlives a clean shutdown.
    fn drop(&mut self) {
        if let Some(link) = self.link.take() {
            link.close();
        }
        for staged in self.state.take_pending_cleanups() {
            self.cleanup_staged(staged);
        }
        for closing in self.closing.drain(..) {
            // A close that panicked has nothing left to report.
            let _ = closing.join();
        }
        for cleanup in self.cleanups.drain(..) {
            let _ = cleanup.join();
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

/// Metadata tuple that detects atomic rename replacements of `seen.toml` even when coarse
/// filesystem timestamps or identical byte lengths collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    ino: u64,
}

fn stamp(path: &Path) -> Result<FileStamp, io::ErrorKind> {
    fs::metadata(path)
        .and_then(|metadata| {
            let modified = metadata.modified()?;
            #[cfg(unix)]
            let ino = std::os::unix::fs::MetadataExt::ino(&metadata);
            Ok(FileStamp {
                modified,
                len: metadata.len(),
                #[cfg(unix)]
                ino,
            })
        })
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
    use crate::session::{LinkState, SendState};
    use crate::test_support::{FakeImsg, NoOpener, fixture};

    const WAIT: Duration = Duration::from_secs(10);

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
            stager: Arc::new(LocalFileStager),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing {
                backoff_start: Duration::ZERO,
                ..Timing::default()
            },
            previews: None,
            cache: CacheConfig::default(),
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
            OpenerKind::Command(CommandOpener("xdg-open".to_owned()))
        );
        assert_eq!(
            opener_for(&UiConfig::default(), Platform::MacOs),
            OpenerKind::Command(CommandOpener("open".to_owned()))
        );
        assert_eq!(
            opener_for(&UiConfig::default(), Platform::Windows),
            OpenerKind::WindowsDefault(WindowsOpener)
        );
        let ui = UiConfig {
            open_command: Some("synthetic-viewer".to_owned()),
            ..UiConfig::default()
        };
        assert_eq!(
            opener_for(&ui, Platform::MacOs),
            OpenerKind::Command(CommandOpener("synthetic-viewer".to_owned()))
        );
        assert_eq!(
            opener_for(&ui, Platform::Windows),
            OpenerKind::Command(CommandOpener("synthetic-viewer".to_owned()))
        );
        let _ = opener_for(&UiConfig::default(), Platform::Windows).into_arc();
        let _ = opener_for(&ui, Platform::Windows).into_arc();
    }

    #[test]
    fn only_ssh_mode_copies_attachments() {
        let ssh = Mode::Ssh {
            host: "mac".to_owned(),
            imsg_path: "/opt/imsg".to_owned(),
        };
        assert_eq!(fetcher_for(&ssh), Some(SshFetcher::new("mac")));
        let local = Mode::Local {
            imsg: PathBuf::from("/usr/local/bin/imsg"),
        };
        assert_eq!(fetcher_for(&local), None);
    }

    #[test]
    fn progress_is_reported_at_most_every_100_ms() {
        let start = Instant::now();
        let mut last = start;
        let due: Vec<bool> = [0, 50, 99, 100, 150, 199, 200, 450]
            .into_iter()
            .map(|ms| progress_due(&mut last, start + Duration::from_millis(ms)))
            .collect();
        assert_eq!(due, [false, false, false, true, false, false, true, true]);
    }

    #[test]
    fn timing_default_prunes_every_24_hours() {
        assert_eq!(Timing::default().prune_interval, Duration::from_hours(24));
    }

    #[test]
    fn for_mode_configures_previews_and_cache() {
        let mut config = crate::config::Config::default();
        config.photos.prefetch_max_mb = 25;
        config.cache = crate::config::CacheConfig {
            max_age_days: 14,
            max_mb: 512,
        };
        let ssh = Mode::Ssh {
            host: "mac.example.com".to_owned(),
            imsg_path: "/opt/imsg".to_owned(),
        };
        let local = Mode::Local {
            imsg: PathBuf::from("/usr/local/bin/imsg"),
        };

        assert_eq!(
            converter_kind_for(&ssh),
            ConverterKind::Ssh(SshPreviewConverter::new("mac.example.com"))
        );
        assert_eq!(
            converter_kind_for(&local),
            ConverterKind::Local(LocalPreviewConverter)
        );

        let ssh_on =
            SessionOptions::for_mode(&ssh, &config, Platform::Other, false, None, true).unwrap();
        let previews = ssh_on.previews.expect("inline photos enabled");
        assert_eq!(previews.prefetch_max_bytes, 25 * 1024 * 1024);
        assert_eq!(ssh_on.cache, config.cache);

        let local_off =
            SessionOptions::for_mode(&local, &config, Platform::MacOs, false, None, false).unwrap();
        assert!(local_off.previews.is_none());
        assert_eq!(local_off.cache, config.cache);
    }

    #[test]
    fn convert_preview_hits_cache_and_logs_failures_by_kind_only() {
        use crate::cache;
        use crate::test_support::FakeConverter;

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("protocol.log");
        let cached = dir.path().join("cache/previews/MSG-1-0.jpg");
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"cached preview").unwrap();
        let old = SystemTime::now() - Duration::from_secs(120);
        cache::set_modified(&cached, old).unwrap();

        let converter = FakeConverter::new().fail("secret /Users/example/secret.heic failure");
        let options = SessionOptions {
            spawner: Arc::new(FakeImsg::new()),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(LocalFileStager),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: Some(ProtocolLog::open(&log_path).unwrap()),
            timing: Timing::default(),
            previews: Some(PreviewOptions {
                converter: Arc::new(converter.clone()),
                prefetch_max_bytes: 1024,
            }),
            cache: crate::config::CacheConfig::default(),
        };
        let (inbox_tx, inbox) = mpsc::channel();
        let (events_tx, _events) = mpsc::channel();
        let mut core = Core::new(options, inbox_tx, events_tx);

        core.convert_preview(PreviewJob {
            message_id: 1,
            index: 0,
            remote: "/Users/example/Library/Messages/Attachments/ab/1.heic".to_owned(),
            dest: cached.clone(),
        });
        assert_eq!(converter.calls(), 0);
        assert!(fs::metadata(&cached).unwrap().modified().unwrap() > old);
        assert_eq!(
            core.follow_ups.pop_front(),
            Some(Input::Preview(PreviewOutcome {
                message_id: 1,
                index: 0,
                result: Ok(cached),
            }))
        );

        let missing_dest = dir.path().join("cache/previews/MSG-2-0.jpg");
        core.convert_preview(PreviewJob {
            message_id: 2,
            index: 0,
            remote: "/Users/example/Library/Messages/Attachments/ab/2.heic".to_owned(),
            dest: missing_dest,
        });
        let msg = inbox.recv_timeout(WAIT).expect("preview outcome");
        assert!(matches!(
            msg,
            Msg::Previewed(PreviewOutcome {
                message_id: 2,
                index: 0,
                result: Err(_),
            })
        ));
        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(log_text.contains(" preview failed Other\n"), "{log_text}");
        assert!(!log_text.contains("/Users/example"), "{log_text}");
        assert!(!log_text.contains("secret"), "{log_text}");

        core.converter = None;
        core.convert_preview(PreviewJob {
            message_id: 3,
            index: 0,
            remote: "/Users/example/Library/Messages/Attachments/ab/3.heic".to_owned(),
            dest: dir.path().join("cache/previews/MSG-3-0.jpg"),
        });
        assert!(matches!(
            core.follow_ups.pop_front(),
            Some(Input::Preview(PreviewOutcome {
                message_id: 3,
                index: 0,
                result: Err(_),
            }))
        ));
    }

    #[test]
    fn seen_stamp_detects_atomic_replace_and_size_change_with_same_mtime() {
        use crate::cache;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SEEN_FILE);
        let fixed_mtime = SystemTime::now() - Duration::from_secs(60);

        let mut first = SeenMap::default();
        first.record("CHAT-1", "2026-12-09T12:00:00Z".parse().unwrap());
        first.save(&path).unwrap();
        cache::set_modified(&path, fixed_mtime).unwrap();

        let options = SessionOptions {
            spawner: Arc::new(FakeImsg::new()),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(LocalFileStager),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing::default(),
            previews: None,
            cache: CacheConfig::default(),
        };
        let (inbox_tx, _inbox) = mpsc::channel();
        let (events_tx, _events) = mpsc::channel();
        let mut core = Core::new(options, inbox_tx, events_tx);
        assert!(core.seen_changed().is_none());

        // Atomic replace via SeenMap::save with identical byte length and identical mtime:
        // on unix, the new inode triggers a reload.
        let mut second = SeenMap::default();
        second.record("CHAT-1", "2026-12-09T13:00:00Z".parse().unwrap());
        second.save(&path).unwrap();
        cache::set_modified(&path, fixed_mtime).unwrap();
        #[cfg(unix)]
        {
            let reloaded = core
                .seen_changed()
                .expect("atomic replace with same mtime and len should reload");
            assert_eq!(
                reloaded.get("CHAT-1"),
                Some("2026-12-09T13:00:00Z".parse().unwrap())
            );
        }

        // In-place length change with identical mtime also triggers a reload on every platform.
        let mut third = second;
        third.record("CHAT-2", "2026-12-09T14:00:00Z".parse().unwrap());
        let text = "[seen]\n\"CHAT-1\" = \"2026-12-09T13:00:00Z\"\n\"CHAT-2\" = \"2026-12-09T14:00:00Z\"\n";
        fs::write(&path, text).unwrap();
        cache::set_modified(&path, fixed_mtime).unwrap();
        let reloaded = core
            .seen_changed()
            .expect("size change with same mtime should reload");
        assert_eq!(
            reloaded.get("CHAT-2"),
            Some("2026-12-09T14:00:00Z".parse().unwrap())
        );
    }

    #[test]
    fn cache_pruned_and_load_preview_evict_missing_ready_previews() {
        use crate::session::PreviewState;
        use crate::test_support::FakeConverter;

        let dir = tempfile::tempdir().unwrap();
        let converter = FakeConverter::new();
        let mut msg = json!({
            "id": 10,
            "chat_id": 1,
            "guid": "MSG-0010",
            "sender": "+15555550101",
            "is_from_me": false,
            "text": "",
            "created_at": "2026-12-09T12:00:00.000Z",
            "attachments": [{
                "transfer_name": "pic.heic",
                "mime_type": "image/heic",
                "total_bytes": 500,
                "missing": false,
                "original_path": "/Users/example/Library/Messages/Attachments/ab/10.heic",
            }],
            "reactions": [],
        });
        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply("messages.history", json!({"messages": [msg.take()]}));
        let options = SessionOptions {
            spawner: Arc::new(fake),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(LocalFileStager),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing::default(),
            previews: Some(PreviewOptions {
                converter: Arc::new(converter.clone()),
                prefetch_max_bytes: 1024,
            }),
            cache: CacheConfig::default(),
        };
        let (inbox_tx, inbox) = mpsc::channel();
        let (events_tx, _events) = mpsc::channel();
        let mut core = Core::new(options, inbox_tx, events_tx);
        core.start();
        // status, watch.subscribe, chats.list
        for _ in 0..3 {
            let m = inbox.recv_timeout(WAIT).unwrap();
            core.receive(m);
        }
        core.receive(Msg::Action(Action::OpenChat { chat_id: 1 }));
        // messages.history + Previewed
        for _ in 0..2 {
            let m = inbox.recv_timeout(WAIT).unwrap();
            core.receive(m);
        }
        let cached_path = core
            .state
            .ready_preview_path(10, 0)
            .expect("preview should be Ready")
            .to_owned();
        assert!(cached_path.is_file());
        assert_eq!(converter.calls(), 1);

        // Simulate cache prune evicting the preview file on disk.
        fs::remove_file(&cached_path).unwrap();
        core.receive(Msg::CachePruned);
        assert!(core.state.ready_preview_path(10, 0).is_none());

        // LoadPreview regenerates it.
        core.receive(Msg::Action(Action::LoadPreview {
            message_id: 10,
            index: 0,
        }));
        let m = inbox.recv_timeout(WAIT).unwrap();
        core.receive(m);
        assert!(core.state.ready_preview_path(10, 0).is_some());
        assert_eq!(converter.calls(), 2);

        // Removing the file again and invoking LoadPreview directly (before CachePruned arrives)
        // also evicts the stale Ready state and reconverts.
        fs::remove_file(&cached_path).unwrap();
        core.receive(Msg::Action(Action::LoadPreview {
            message_id: 10,
            index: 0,
        }));
        assert!(core.state.ready_preview_path(10, 0).is_none());
        let m = inbox.recv_timeout(WAIT).unwrap();
        core.receive(m);
        assert!(core.state.ready_preview_path(10, 0).is_some());
        assert_eq!(converter.calls(), 3);
        let _ = PreviewState::None;
    }

    #[test]
    fn fetch_concurrency_is_bounded_and_drains_queue() {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;

        struct TrackingFetcher {
            active: AtomicUsize,
            max_active: AtomicUsize,
            completed: AtomicUsize,
        }

        impl Fetcher for TrackingFetcher {
            fn fetch(
                &self,
                _remote: &str,
                dest: &mut dyn Write,
                _progress: &mut dyn FnMut(u64),
            ) -> io::Result<()> {
                let now_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(now_active, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(30));
                dest.write_all(b"synthetic bytes")?;
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let fetcher = Arc::new(TrackingFetcher {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
        });
        let options = SessionOptions {
            spawner: Arc::new(FakeImsg::new()),
            fetcher: Some(fetcher.clone()),
            opener: Arc::new(NoOpener),
            stager: Arc::new(LocalFileStager),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing::default(),
            previews: None,
            cache: CacheConfig::default(),
        };
        let (inbox_tx, inbox) = mpsc::channel();
        let (events_tx, _events) = mpsc::channel();
        let mut core = Core::new(options, inbox_tx, events_tx);

        let total = MAX_CONCURRENT_FETCHES + 3;
        for i in 0..total {
            core.fetch(FetchJob {
                message_id: i64::try_from(i + 1).unwrap(),
                index: 0,
                remote: format!("/remote/{i}.bin"),
                dest: dir
                    .path()
                    .join(format!("cache/attachments/MSG-{i}-0/f.bin")),
            });
        }
        assert_eq!(core.fetches_in_flight, MAX_CONCURRENT_FETCHES);
        assert_eq!(core.fetch_queue.len(), 3);

        let mut finished = 0;
        while finished < total {
            let msg = inbox.recv_timeout(WAIT).expect("fetch message");
            if matches!(msg, Msg::Fetched(_)) {
                finished += 1;
            }
            core.receive(msg);
        }
        assert_eq!(core.fetches_in_flight, 0);
        assert!(core.fetch_queue.is_empty());
        assert_eq!(fetcher.completed.load(Ordering::SeqCst), total);
        let peak = fetcher.max_active.load(Ordering::SeqCst);
        assert!(
            peak <= MAX_CONCURRENT_FETCHES,
            "peak concurrency {peak} exceeded {MAX_CONCURRENT_FETCHES}"
        );
    }

    #[test]
    fn stop_on_drop_signals_and_joins_pruner_thread() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox_tx, _inbox) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = Arc::clone(&exited);
        let cache_dir = dir.path().join("cache");
        let guard = StopOnDrop {
            stop: Some(stop_tx),
            thread: Some(thread::spawn(move || {
                prune_every(
                    &cache_dir,
                    &CacheConfig::default(),
                    Duration::from_hours(1),
                    None,
                    &inbox_tx,
                    &stop_rx,
                );
                exited_flag.store(true, Ordering::SeqCst);
            })),
        };
        drop(guard);
        assert!(
            exited.load(Ordering::SeqCst),
            "pruner thread must finish before StopOnDrop returns"
        );
    }

    #[test]
    fn send_status_emits_delivery_and_read_events_without_logging_guid() {
        use crate::session::DeliveryStatus;

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("protocol.log");
        let mut status = fixture("status-ready.json");
        status["methods"]
            .as_array_mut()
            .unwrap()
            .push(Value::from("message.send_status"));

        let now = Timestamp::now();
        let read_ts: Timestamp = "2026-12-12T12:01:00Z".parse().unwrap();
        let secret_guid = "SECRET-MSG-GUID-5550199";
        let fake = FakeImsg::new()
            .reply("status", status)
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply(
                "messages.history",
                json!({"messages": [{
                    "id": 42, "chat_id": 1, "guid": secret_guid, "is_from_me": true,
                    "text": "hello there", "created_at": now.to_string(),
                    "attachments": [], "reactions": [],
                }]}),
            )
            .reply_once(
                "message.send_status",
                json!({
                    "ok": true, "guid": secret_guid, "send_state": "delivered",
                    "delivered_at": "2026-12-12T12:00:05Z",
                    "status_fields": {"is_sent": true, "is_delivered": true, "error": 0}
                }),
            )
            .reply(
                "message.send_status",
                json!({
                    "ok": true, "guid": secret_guid, "send_state": "delivered",
                    "status_fields": {"is_delivered": true, "error": 0, "date_read": read_ts.to_string()}
                }),
            );

        let session = Session::open(SessionOptions {
            spawner: Arc::new(fake.clone()),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(LocalFileStager),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: Some(ProtocolLog::open(&log_path).unwrap()),
            timing: Timing {
                tick: Duration::from_millis(5),
                send_status_fast: Duration::from_millis(20),
                send_status_slow: Duration::from_millis(60),
                chats_refresh: Duration::from_secs(600),
                prune_interval: Duration::from_secs(600),
                ..Timing::default()
            },
            previews: None,
            cache: CacheConfig::default(),
        });

        let (mut connected, mut listed) = (false, false);
        while !(connected && listed) {
            match session.next_event().expect("startup event") {
                Event::Link(LinkState::Connected) => connected = true,
                Event::Chats(_) => listed = true,
                _ => {}
            }
        }
        session.send(Action::OpenChat { chat_id: 1 });

        let (mut saw_delivered, mut saw_read) = (false, false);
        let deadline = Instant::now() + WAIT;
        while !(saw_delivered && saw_read) {
            assert!(Instant::now() < deadline, "timed out waiting for status");
            if let Event::Conversation(Some(conv)) = session.next_event().expect("conv event")
                && let Some(msg) = conv.messages.first()
            {
                match msg.delivery {
                    Some(DeliveryStatus::Delivered { .. }) => saw_delivered = true,
                    Some(DeliveryStatus::Read { at }) if at == Some(read_ts) => saw_read = true,
                    _ => {}
                }
            }
        }
        session.close();

        let status_reqs: Vec<_> = fake
            .requests()
            .into_iter()
            .filter(|r| r["method"] == "message.send_status")
            .collect();
        assert!(status_reqs.len() >= 2, "{status_reqs:?}");
        assert_eq!(status_reqs[0]["params"], json!({"guid": secret_guid}));

        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(log_text.contains(" message.send_status\n"), "{log_text}");
        assert!(!log_text.contains(secret_guid), "{log_text}");
    }

    #[test]
    fn session_direct_send_transitions_and_redacts_log() {
        let new_chat = json!({
            "id": 99,
            "guid": "iMessage;-;+15555550199",
            "identifier": "+15555550199",
            "last_message_at": "2026-12-12T10:00:00.000Z",
            "is_group": false,
            "participants": ["+15555550199"],
            "unread_count": 0
        });
        let mut chats_after = fixture("chats.json");
        chats_after["chats"]
            .as_array_mut()
            .unwrap()
            .insert(0, new_chat.clone());
        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply_once("chats.list", fixture("chats.json"))
            .reply("chats.list", chats_after)
            .reply(
                "send",
                json!({"ok": true, "id": 500, "guid": "M-500", "chat_guid": "iMessage;-;+15555550199"}),
            )
            .reply("chats.get", new_chat)
            .reply(
                "messages.history",
                json!({"messages": [{
                    "id": 500,
                    "chat_id": 99,
                    "guid": "M-500",
                    "is_from_me": true,
                    "text": "Secret synthetic hello",
                    "created_at": "2026-12-12T10:00:00.000Z"
                }]}),
            );
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("protocol.log");
        let options = SessionOptions {
            spawner: Arc::new(fake),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(LocalFileStager),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: Some(ProtocolLog::open(&log_path).unwrap()),
            timing: Timing {
                tick: Duration::from_millis(5),
                chats_refresh: Duration::from_secs(600),
                ..Timing::default()
            },
            previews: None,
            cache: CacheConfig::default(),
        };
        let session = Arc::new(Session::open(options));
        let (ev_tx, ev_rx) = mpsc::channel();
        let reader = Arc::clone(&session);
        thread::spawn(move || {
            while let Some(event) = reader.next_event() {
                if ev_tx.send(event).is_err() {
                    break;
                }
            }
        });
        let next = || ev_rx.recv_timeout(WAIT).expect("event timeout");
        while !matches!(next(), Event::Chats(_)) {}

        session.send(Action::StartDirect {
            to: "+15555550199".to_owned(),
        });
        let view = loop {
            if let Event::DirectConversation(Some(v)) = next() {
                break v;
            }
        };
        assert_eq!((view.to.as_str(), view.can_send), ("+15555550199", true));

        session.send(Action::SendText {
            text: "Secret synthetic hello".to_owned(),
        });
        let mut saw_closed = false;
        let conv = loop {
            match next() {
                Event::DirectConversation(None) => saw_closed = true,
                Event::Conversation(Some(c)) if c.chat_id == 99 && c.messages.len() == 1 => {
                    break c;
                }
                _ => {}
            }
        };
        assert!(saw_closed);
        assert_eq!(
            conv.messages[0].body,
            crate::session::Body::Text("Secret synthetic hello".to_owned())
        );
        session.close();

        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(log_text.contains("send"), "{log_text}");
        for forbidden in ["+15555550199", "Secret synthetic hello", "M-500"] {
            assert!(!log_text.contains(forbidden), "{forbidden} in {log_text}");
        }
    }

    #[test]
    fn session_send_attachment_stages_sends_cleans_up_and_redacts_log() {
        use crate::test_support::FakeFileStager;

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("protocol.log");
        let secret_file = dir.path().join("secret-photo.png");
        fs::write(&secret_file, b"synthetic bytes").unwrap();

        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply("messages.history", fixture("history-direct.json"))
            .reply("send", json!({"ok": true, "id": 900}));
        let stager = FakeFileStager::new();
        let options = SessionOptions {
            spawner: Arc::new(fake.clone()),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(stager.clone()),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: Some(ProtocolLog::open(&log_path).unwrap()),
            timing: Timing {
                tick: Duration::from_millis(5),
                ..Timing::default()
            },
            previews: None,
            cache: CacheConfig::default(),
        };
        let session = Arc::new(Session::open(options));
        let (ev_tx, ev_rx) = mpsc::channel();
        let reader = Arc::clone(&session);
        thread::spawn(move || {
            while let Some(ev) = reader.next_event() {
                if ev_tx.send(ev).is_err() {
                    break;
                }
            }
        });
        let recv = || ev_rx.recv_timeout(Duration::from_secs(2));
        while let Ok(ev) = recv() {
            if matches!(ev, Event::Chats(_)) {
                break;
            }
        }
        session.send(Action::OpenChat { chat_id: 1 });
        while let Ok(ev) = recv() {
            if matches!(ev, Event::Conversation(Some(_))) {
                break;
            }
        }
        session.send(Action::SendAttachment {
            path: secret_file.clone(),
            text: Some("secret caption text".to_owned()),
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_sent = false;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            match ev_rx.recv_timeout(left) {
                Ok(Event::Conversation(Some(view)))
                    if view
                        .messages
                        .iter()
                        .any(|m| m.send_state == Some(SendState::Sent)) =>
                {
                    saw_sent = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        session.close();

        assert!(saw_sent, "expected Sent state after staging + send");
        assert_eq!(stager.staged_requests(), vec![secret_file]);
        assert_eq!(stager.cleaned().len(), 1);
        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(!log_text.contains("secret-photo.png"), "{log_text}");
        assert!(!log_text.contains("secret caption text"), "{log_text}");
        assert!(!log_text.contains("tapback-send."), "{log_text}");
    }

    #[test]
    fn upload_concurrency_is_bounded_and_drains_queue() {
        use std::sync::atomic::AtomicUsize;

        struct TrackingStager {
            active: AtomicUsize,
            max_active: AtomicUsize,
            completed: AtomicUsize,
        }

        impl FileStager for TrackingStager {
            fn stage(&self, local_path: &Path) -> io::Result<StagedFile> {
                let now_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(now_active, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(25));
                self.active.fetch_sub(1, Ordering::SeqCst);
                let n = self.completed.fetch_add(1, Ordering::SeqCst) + 1;
                let dir = format!("/tmp/tapback-send.trk{n}");
                Ok(StagedFile {
                    remote_path: format!(
                        "{dir}/{}",
                        local_path.file_name().unwrap().to_string_lossy()
                    ),
                    cleanup_dir: Some(dir),
                })
            }

            fn cleanup(&self, _staged: &StagedFile) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let stager = Arc::new(TrackingStager {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
        });
        let options = SessionOptions {
            spawner: Arc::new(FakeImsg::new()),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: stager.clone(),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing::default(),
            previews: None,
            cache: CacheConfig::default(),
        };
        let (inbox_tx, inbox) = mpsc::channel();
        let (events_tx, _events) = mpsc::channel();
        let mut core = Core::new(options, inbox_tx, events_tx);

        let total = MAX_CONCURRENT_UPLOADS + 3;
        for i in 0..total {
            core.stage_upload(StageJob {
                local: u64::try_from(i + 1).unwrap(),
                path: PathBuf::from(format!("/synthetic/{i}.png")),
            });
        }
        assert_eq!(core.uploads_in_flight, MAX_CONCURRENT_UPLOADS);
        assert_eq!(core.upload_queue.len(), 3);

        let mut finished = 0;
        while finished < total {
            let msg = inbox.recv_timeout(WAIT).expect("staged message");
            if matches!(msg, Msg::Staged(_)) {
                finished += 1;
            }
            core.receive(msg);
        }
        assert_eq!(core.uploads_in_flight, 0);
        assert!(core.upload_queue.is_empty());
        assert_eq!(stager.completed.load(Ordering::SeqCst), total);
        assert!(stager.max_active.load(Ordering::SeqCst) <= MAX_CONCURRENT_UPLOADS);
    }

    #[test]
    fn upload_finishing_after_session_closes_cleans_up_orphaned_temp_dir() {
        use std::sync::Barrier;

        use crate::test_support::FakeFileStager;

        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let stager = FakeFileStager::new().barrier(Arc::clone(&barrier));
        let options = SessionOptions {
            spawner: Arc::new(FakeImsg::new()),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(stager.clone()),
            state_dir: dir.path().to_owned(),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing::default(),
            previews: None,
            cache: CacheConfig::default(),
        };
        let (inbox_tx, inbox_rx) = mpsc::channel();
        let (events_tx, _events) = mpsc::channel();
        let mut core = Core::new(options, inbox_tx, events_tx);

        core.stage_upload(StageJob {
            local: 1,
            path: PathBuf::from("/synthetic/orphan.png"),
        });
        // Close the session's inbox before the worker completes staging.
        drop(core);
        drop(inbox_rx);
        barrier.wait();

        let deadline = Instant::now() + WAIT;
        while stager.cleaned().is_empty() {
            assert!(
                Instant::now() < deadline,
                "orphaned staged file was not cleaned up"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(stager.cleaned().len(), 1);
        assert_eq!(
            stager.cleaned()[0].cleanup_dir.as_deref(),
            Some("/tmp/tapback-send.fake1")
        );
    }
}
