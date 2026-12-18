//! The session's state machine: inputs in, effects out. It never blocks, spawns or reads a clock;
//! the runner passes the time in with every input and carries out the effects in order.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::views::{FetchJob, FetchOutcome, PreviewJob, PreviewOutcome, StageJob, StageOutcome};
use super::{
    Action, AttachmentKind, AttachmentState, AttachmentView, Body, ChatView, ConversationView,
    DeliveryStatus, DirectConversationView, Event, FailReason, LinkState, MessageKey, MessageView,
    Notice, PreviewSettings, PreviewState, ReactionCount, ReplyView, SearchHitView, SeenMap,
    SendState, Timing,
};
use crate::attach::{AttachError, cache_path, messages_dir, validate};
use crate::imsg::link::{LinkError, LinkEvent, LinkExit};
use crate::imsg::types::{
    Attachment, Chat, Message, Mutation, Notification, Reaction, RpcError, SendResult,
    SendStatusResult, Status, strip_part_prefix,
};
use crate::preview::preview_cache_path;
use crate::stage::StagedFile;

/// The methods tapback cannot work without, checked against `status.methods`. Only that list
/// counts: `supported_methods` also names bridge methods, which fail without the bridge.
const REQUIRED_METHODS: [&str; 4] = ["chats.list", "messages.history", "watch.subscribe", "send"];
/// How many chats `chats.list` asks for. imsg returns 20 by default and has no offset, so this is
/// the whole list tapback can show.
const CHATS_LIMIT: u32 = 100;
/// How many messages one `messages.history` page asks for.
const HISTORY_LIMIT: usize = 50;
/// How many hits one `messages.search` request asks for.
const SEARCH_LIMIT: usize = 50;
/// Expanding forward-probe window durations (1h, 1d, 7d, 30d, 365d) before falling back to an
/// open-ended query to the live tail.
const EXPAND_STEPS_SECS: [i64; 5] = [3_600, 86_400, 7 * 86_400, 30 * 86_400, 365 * 86_400];
/// Caps bisection halvings in Path 2 forward probing so timestamp collisions cannot loop.
const MAX_BISECT: u8 = 40;
/// The reactor of the user's own reactions.
const ME: &str = "me";
/// iMessage's stand-in for an attachment in a message's text.
const ATTACHMENT_PLACEHOLDER: char = '\u{FFFC}';
/// The tapback kinds imsg names; any other kind is shown by its emoji.
const TAPBACKS: [&str; 6] = ["love", "like", "dislike", "laugh", "emphasis", "question"];
/// How much of an answered message a reply quotes.
const QUOTE_CHARS: usize = 60;
/// Maximum character length of a chat-list message preview, including the trailing `…`.
const PREVIEW_MAX_CHARS: usize = 120;
/// imsg's error for a send its send lane refused because an earlier send still holds it. Only a
/// new child clears the lane, so every send on this link would fail the same way.
const LANE_BLOCKED: i64 = -32004;
/// imsg's error for a request that needs the Mac's message database while it cannot be read. The
/// same imsg answers once it can read it again, so the request is asked again on the same link.
const DATABASE_UNAVAILABLE: i64 = -32002;
/// JSON-RPC's errors for a method the server does not know and for params it refuses. Every link
/// starts with the same requests, so a startup request refused this way fails on every new link.
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
/// What ssh writes to stderr when the Mac refuses it in a way only the user can fix, such as a key,
/// the known hosts, the host name, the ssh config's permissions or the algorithms on offer: no
/// other try can work until one of them changes.
const SSH_REFUSALS: [&str; 6] = [
    "Permission denied",
    "Host key verification failed",
    "Could not resolve hostname",
    "Too many authentication failures",
    "Bad owner or permissions",
    "Unable to negotiate",
];

/// How many photo preview conversions may run concurrently in the runner.
const MAX_CONCURRENT_PREVIEWS: usize = 2;
/// Maximum queued background live-arrival previews so bursts of incoming photos across chats
/// cannot grow the queue without bound.
const MAX_QUEUED_LIVE_PREVIEWS: usize = 64;
/// How many newest messages of an open chat are auto-prefetched when its first page loads.
const PREFETCH_NEWEST_MESSAGES: usize = 20;
/// How many recently closed live-tail chats stay in memory for instant reopening.
const CHAT_CACHE_CAPACITY: usize = 20;
/// Maximum messages retained per cached chat; older rows are trimmed with `has_older = true`.
const MAX_CACHED_MESSAGES_PER_CHAT: usize = 200;
/// Maximum `(chat_id, guid)` delivery receipts cached in memory across chat switches.
const DELIVERY_CACHE_CAPACITY: usize = 64;
/// Messages newer than this poll `message.send_status` on the fast cadence (`Timing::send_status_fast`).
const SEND_STATUS_FAST_WINDOW_SECS: i64 = 2 * 60;
/// Messages older than this are checked once on open with no ongoing polling.
const SEND_STATUS_SLOW_WINDOW_SECS: i64 = 24 * 60 * 60;
/// Maximum deferred remote upload temp directories kept while disconnected so repeated drops
/// cannot grow memory without bound.
const MAX_DEFERRED_CLEANUPS: usize = 64;

/// What the state starts from.
pub(crate) struct StateConfig {
    pub timing: Timing,
    /// Never send, for dev runs against a real Mac.
    pub read_only: bool,
    /// imsg runs over ssh, so an attachment is copied here before it opens.
    pub remote: bool,
    /// Holds attachments copied from the Mac.
    pub cache_dir: PathBuf,
    /// The seen map as loaded when the session opened.
    pub seen: SeenMap,
    /// Inline photo preview settings, or `None` when previews are disabled.
    pub previews: Option<PreviewSettings>,
}

/// When an input happened. `mono` drives every deadline, so a wall clock that jumps cannot fire
/// or stall one; `wall` stamps what the user sees.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Now {
    pub mono: Instant,
    pub wall: Timestamp,
}

/// Everything that can happen to the state.
// Each input is moved once through the runner's inbox and matched, never stored in bulk, so
// boxing the link event would add an allocation per message for nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Input {
    Action(Action),
    Link(LinkEvent<Tag>),
    /// The link the last `StartLink` asked for is running.
    LinkStarted,
    /// The last `StartLink` could not spawn the child; `not_found` when its program does not
    /// exist.
    SpawnFailed {
        not_found: bool,
    },
    /// Sent every `Timing::tick`; deadlines are checked here.
    Tick,
    /// How far the copy of an attachment has come: `done` bytes so far.
    FetchProgress {
        message_id: i64,
        index: usize,
        done: u64,
    },
    /// How the copy of an attachment ended.
    Fetch(FetchOutcome),
    /// How starting the viewer on an attachment went; `Err` says why, for the window.
    Opened {
        message_id: i64,
        index: usize,
        result: Result<(), String>,
    },
    /// How converting an inline photo preview ended.
    Preview(PreviewOutcome),
    /// How staging a local attachment for `send` ended.
    Staged(StageOutcome),
    /// Cached preview files that are no longer on disk (for example after a cache prune), so
    /// clicking or revisiting them can regenerate the preview.
    PreviewsEvicted(Vec<(i64, usize)>),
    /// The seen file changed on disk, as another window saved it; the map is what it now holds.
    SeenChanged(SeenMap),
    /// The runner could not hand the request carrying `tag` to a link, so no answer will come.
    RequestFailed {
        tag: Tag,
        error: LinkError,
    },
}

/// What the runner does for the state, in order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Effect {
    /// Send on the link; the answer comes back as a `Response` carrying `tag`.
    Request {
        method: &'static str,
        params: Option<Value>,
        tag: Tag,
    },
    /// Hand an event to the window.
    Emit(Event),
    /// Spawn a link, then send `LinkStarted` or `SpawnFailed`.
    StartLink,
    /// Close the link. Its `Ended` may still arrive.
    StopLink,
    WriteSeen(SeenMap),
    /// Copy an attachment into the cache, sending `FetchProgress` as it goes and `Fetch` with how
    /// it ended. A file already at the job's `dest` is a finished copy, so it counts as copied
    /// at once.
    Fetch(FetchJob),
    /// Open a file with the user's opener, then send `Opened` with how it went.
    Open {
        message_id: i64,
        index: usize,
        path: PathBuf,
    },
    /// Convert a photo attachment into a cached JPEG preview, then send `Preview` with how it
    /// ended.
    ConvertPreview(PreviewJob),
    /// Stage a local file on the Mac for `send`, then report [`Input::Staged`].
    StageUpload(StageJob),
    /// Best-effort removal of a staged temporary directory on the Mac.
    CleanupStaged(StagedFile),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryKind {
    Initial,
    Older,
    Anchor,
    AnchorRetry,
    Newer,
}

/// What a request was for, so its answer reaches the code that asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tag {
    Status(StatusFor),
    Subscribe,
    ChatsList {
        seq: u64,
    },
    ChatsGet {
        chat_id: i64,
        seq: u64,
    },
    History {
        chat_id: i64,
        kind: HistoryKind,
        /// Which opening of the chat asked, so an answer to an earlier opening cannot change
        /// the current one.
        open: u64,
    },
    After {
        chat_id: i64,
        open: u64,
    },
    /// A send, by the local id of the row that shows it.
    Send {
        local: u64,
    },
    /// A `messages.search` request, numbered so stale answers are dropped.
    Search {
        seq: u64,
    },
    /// A low-priority background `messages.history` request to warm `ChatCache`.
    Prefetch {
        chat_id: i64,
        epoch: u64,
    },
    /// A `message.send_status` poll for the open live-tail chat's newest outgoing row.
    SendStatus {
        chat_id: i64,
        open: u64,
        seq: u64,
    },
}

struct InFlightSendStatus {
    chat_id: i64,
    open: u64,
    seq: u64,
    guid: String,
}

/// Tracks the monitored `(chat_id, open_generation, guid)` and when to poll it next.
struct SendStatusPoll {
    chat_id: i64,
    open: u64,
    guid: String,
    /// `None` while a poll is in flight or after polling stops (terminal status or >24 h old).
    next_poll: Option<Instant>,
}

/// Bounded least-recently-updated cache of delivery receipts keyed by `(chat_id, guid)`
/// (back = most recently updated; reads do not promote).
#[derive(Default)]
struct DeliveryCache {
    entries: VecDeque<(i64, String, DeliveryStatus)>,
}

impl DeliveryCache {
    fn get(&self, chat_id: i64, guid: &str) -> Option<DeliveryStatus> {
        self.entries
            .iter()
            .find(|(id, g, _)| *id == chat_id && g == guid)
            .map(|(_, _, status)| *status)
    }

    fn insert(&mut self, chat_id: i64, guid: String, status: DeliveryStatus) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(id, g, _)| *id == chat_id && *g == guid)
        {
            self.entries.remove(pos);
        }
        self.entries.push_back((chat_id, guid, status));
        while self.entries.len() > DELIVERY_CACHE_CAPACITY {
            self.entries.pop_front();
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

struct InFlightPrefetch {
    chat_id: i64,
    epoch: u64,
    /// Set when a live watch event touches `chat_id` while the request is in flight, preventing a
    /// pre-event snapshot from entering `ChatCache` or being adopted later.
    dirty: bool,
    /// Generation of `self.open` if the user opened `chat_id` while this prefetch was in flight.
    adopted_open: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusFor {
    /// The first request on every link: it checks the methods and starts the watch feed.
    Startup,
    /// A poll while contact names load.
    Contacts,
}

/// Where the link is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `StartLink` is out; the runner answers with `LinkStarted` or `SpawnFailed`.
    Starting,
    /// The startup `status` is out.
    Checking,
    /// `watch.subscribe` is out. The link counts as connected only once it answers, since
    /// until then no new message can arrive.
    Subscribing,
    Connected,
    /// The link is gone and starts again at `at`.
    Retrying {
        at: Instant,
    },
    /// Stopped until the user asks for another try: waiting cannot fix what went wrong.
    Failed,
}

/// Whether imsg has loaded contact names, which it does in the background after it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contacts {
    /// No `status` on this link has said yet.
    Unknown,
    /// Asking `status` again until names load. `waiting` while a poll is unanswered: polls
    /// must not pile up on a link that stopped answering, which holds only 32 at once.
    Polling {
        next: Instant,
        give_up: Instant,
        waiting: bool,
    },
    Ready,
    /// Names did not load in time. Kept across reconnects, so a Mac that never loads them
    /// raises the notice once rather than after every drop.
    GaveUp,
}

/// One reaction on a loaded message. Live updates add and remove entries by (kind, reactor), so
/// the counts shown are folded from entries rather than kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReactionEntry {
    /// `love`, `like`, `dislike`, `laugh`, `emphasis`, `question`, or the emoji of a custom one.
    kind: String,
    /// `ME` for the user's own, else the reactor's handle.
    reactor: String,
}

/// What rows of a chat not in the list have said so far, while its details are fetched.
#[derive(Default)]
struct Held {
    /// The newest row's time.
    newest: Option<Timestamp>,
    /// Incoming rows not yet read.
    unread: u32,
    /// Newest non-reaction row held while `chats.get` is in flight, by `(created_at, id)`.
    newest_message: Option<Message>,
}

/// Cached sidebar message preview for one chat, keyed by its newest tracked row id.
struct ChatPreview {
    /// Stored row id behind `text`, or `None` while an active local send owns the preview.
    message_id: Option<i64>,
    text: String,
}

/// A message of the open chat, reduced to what the views need.
struct Loaded {
    id: i64,
    guid: String,
    created_at: Timestamp,
    from_me: bool,
    sender: Option<String>,
    /// Explicit display name from imsg when loaded, separate from the fallback handle.
    sender_name: Option<String>,
    /// Raw sender handle kept so later contact-name resolution updates group previews.
    sender_handle: Option<String>,
    /// With the attachment placeholder character stripped; empty when blank.
    text: String,
    unsent: bool,
    edited: bool,
    reply_to: Option<String>,
    reactions: Vec<ReactionEntry>,
    attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NewerProbe {
    floor_ts: Timestamp,
    floor_id: i64,
    phase: ProbePhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbePhase {
    Expanding {
        known_empty_up_to: Timestamp,
        step_index: usize,
        window_end: Option<Timestamp>,
    },
    Bisecting {
        low: Timestamp,
        high: Timestamp,
        probe_end: Timestamp,
        steps: u8,
    },
}

/// A virtual 1:1 conversation open for a handle that has no real chat yet.
struct Direct {
    to: String,
    /// Chat GUID returned by `send`, when imsg provided one, for exact matching on refresh.
    created_guid: Option<String>,
    /// Chat id confirmed by a watch echo during a link drop so the next connected link transitions
    /// cleanly instead of stranding the user in an empty direct pane.
    resolved_chat_id: Option<i64>,
}

/// The chat the window has open.
// Each flag is a separate fact about the chat's paging, so none folds into another.
#[allow(clippy::struct_excessive_bools)]
struct Open {
    chat_id: i64,
    /// What a send names the chat by: it stays valid when the Mac's database is replaced, unlike
    /// `chat_id`.
    guid: String,
    /// Counts openings across the session; carried in history requests.
    generation: u64,
    title: String,
    is_group: bool,
    /// Oldest first.
    messages: Vec<Loaded>,
    /// The first page has arrived, so `has_older` means something.
    loaded: bool,
    /// True after a reconnect, overflow, contacts refresh, or tail catch-up until
    /// `HistoryKind::Initial` answers, preventing stale rows from entering `chat_cache`.
    stale: bool,
    has_older: bool,
    loading_older: bool,
    anchor: Option<(i64, Timestamp)>,
    anchor_retrying: bool,
    has_newer: bool,
    loading_newer: bool,
    after_cursor: Option<i64>,
    newer_probe: Option<NewerProbe>,
}

/// A recently closed or background-prefetched live-tail chat kept warm in memory and updated by
/// live watch events.
struct CachedChat {
    chat_id: i64,
    /// Oldest first.
    messages: Vec<Loaded>,
    has_older: bool,
    prefetched: bool,
}

fn trim_cached_messages(messages: &mut Vec<Loaded>, has_older: &mut bool) {
    if messages.len() > MAX_CACHED_MESSAGES_PER_CHAT {
        let excess = messages.len() - MAX_CACHED_MESSAGES_PER_CHAT;
        messages.drain(..excess);
        *has_older = true;
    }
}

/// Bounded LRU cache of recently closed live-tail chats (back = most recently used).
#[derive(Default)]
struct ChatCache {
    entries: VecDeque<CachedChat>,
}

impl ChatCache {
    fn insert(&mut self, chat_id: i64, mut messages: Vec<Loaded>, mut has_older: bool) {
        trim_cached_messages(&mut messages, &mut has_older);
        if let Some(pos) = self.entries.iter().position(|c| c.chat_id == chat_id) {
            self.entries.remove(pos);
        }
        self.entries.push_back(CachedChat {
            chat_id,
            messages,
            has_older,
            prefetched: false,
        });
        while self.entries.len() > CHAT_CACHE_CAPACITY {
            // `push_front` places newer prefetched entries ahead of older ones, so scanning from
            // the back evicts the oldest prefetched entry first.
            if let Some(pos) = self.entries.iter().rposition(|c| c.prefetched) {
                self.entries.remove(pos);
            } else {
                self.entries.pop_front();
            }
        }
    }

    fn contains_chat(&self, chat_id: i64) -> bool {
        self.entries.iter().any(|c| c.chat_id == chat_id)
    }

    fn has_prefetch_room(&self, keep_targets: &[i64]) -> bool {
        self.entries.len() < CHAT_CACHE_CAPACITY
            || self
                .entries
                .iter()
                .any(|c| c.prefetched && !keep_targets.contains(&c.chat_id))
    }

    fn insert_prefetch(
        &mut self,
        chat_id: i64,
        mut messages: Vec<Loaded>,
        mut has_older: bool,
        keep_targets: &[i64],
    ) {
        trim_cached_messages(&mut messages, &mut has_older);
        if let Some(pos) = self.entries.iter().position(|c| c.chat_id == chat_id) {
            if !self.entries[pos].prefetched {
                return;
            }
            self.entries.remove(pos);
        }
        while self.entries.len() >= CHAT_CACHE_CAPACITY {
            // `push_front` places newer prefetched entries ahead of older ones, so scanning from
            // the back evicts the oldest prefetched entry first.
            let Some(pos) = self
                .entries
                .iter()
                .rposition(|c| c.prefetched && !keep_targets.contains(&c.chat_id))
            else {
                return;
            };
            self.entries.remove(pos);
        }
        self.entries.push_front(CachedChat {
            chat_id,
            messages,
            has_older,
            prefetched: true,
        });
    }

    fn take(&mut self, chat_id: i64) -> Option<CachedChat> {
        let pos = self.entries.iter().position(|c| c.chat_id == chat_id)?;
        self.entries.remove(pos)
    }

    fn contains_message(&self, chat_id: i64, message_id: i64) -> bool {
        self.entries
            .iter()
            .any(|c| c.chat_id == chat_id && c.messages.iter().any(|m| m.id == message_id))
    }

    fn get_mut(&mut self, chat_id: i64) -> Option<&mut CachedChat> {
        self.entries.iter_mut().find(|c| c.chat_id == chat_id)
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

impl CachedChat {
    fn push_live(&mut self, row: Message) {
        if self.messages.iter().any(|m| m.id == row.id) {
            return;
        }
        self.messages.push(Loaded::new(row));
        self.messages.sort_by_key(|m| (m.created_at, m.id));
        trim_cached_messages(&mut self.messages, &mut self.has_older);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingOpen {
    chat_id: i64,
    anchor: Option<(i64, Timestamp)>,
}

/// Which conversation an outgoing send belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SendTarget {
    Chat(i64),
    Direct(String),
}

/// Metadata and staged remote upload info attached to an outgoing message.
struct OutgoingAttachment {
    name: String,
    bytes: Option<u64>,
    kind: AttachmentKind,
    /// Staged remote temp file on the Mac, cleared once cleanup is emitted or deferred.
    staged: Option<StagedFile>,
}

/// A message the user sent, from the Enter until a row imsg stored takes its place.
struct Outgoing {
    /// Numbers the send across the session; its row's `MessageKey::Local`.
    local: u64,
    target: SendTarget,
    /// Target chat's GUID captured at send time so switching chats mid-upload still targets the
    /// original conversation (empty for direct sends until the real chat's GUID is known).
    chat_guid: String,
    /// Original direct recipient handle, kept across direct-to-chat transition so an uploading
    /// attachment can still dispatch via `to` if the new chat's GUID has not arrived yet.
    direct_to: Option<String>,
    /// As typed, which is what imsg was asked to send.
    text: String,
    state: SendState,
    /// When the user sent it, which places its row among the chat's.
    at: Timestamp,
    /// The stored row's id, once the answer names it.
    id: Option<i64>,
    /// The newest row id when the send was asked for: a row at or before it was already there,
    /// so it cannot be this send's echo.
    after: Option<i64>,
    /// Attachment being sent, if any.
    attachment: Option<OutgoingAttachment>,
}

/// A new row the user sent, kept while a send still waiting on its answer could turn out to be
/// it: the echo can arrive before an answer that then says only that the send may have gone.
struct Echo {
    id: i64,
    chat_id: i64,
    /// Trimmed and placeholder-stripped, as the comparison with a send's text is.
    text: String,
    /// True when the stored row carries at least one attachment.
    has_attachment: bool,
}

/// The session's state: how far the link has come and what the window has been shown.
// Each flag is a separate fact about the session or its link, so none folds into another.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct State {
    timing: Timing,
    read_only: bool,
    /// imsg runs behind ssh, which gives exit codes 255 and 127 their meaning, and attachments are
    /// copied before they open.
    remote: bool,
    seen: SeenMap,
    phase: Phase,
    /// How many tries to start a link there have been since a link last stayed connected for
    /// `backoff_reset_after`. Each try waits twice as long as the one before it.
    tries: u32,
    /// When the link connected, while it is connected.
    connected_at: Option<Instant>,
    /// A link has been lost since the session opened, so the next one to connect reloads the open
    /// chat: the cursor replays new rows but not the edits and unsends made in between.
    relinked: bool,
    /// Requests that found the database unreadable, with when each is asked again. Only
    /// `chats.list`, `messages.history`, `messages.after` and the startup `status` are kept here.
    db_retries: Vec<(Instant, Tag)>,
    /// How many answers in a row on this link found the database unreadable: back to 0 once one
    /// gets through, when the link connects, or when it goes. Retries wait on the link's
    /// schedule, counted by this, and the first of a streak tells the window.
    db_tries: u32,
    contacts: Contacts,
    /// True after contacts become ready until the post-warm-up `chats.list` finishes, so front
    /// ends keep showing `"Loading contacts…"` rather than flashing an empty known-contacts list.
    contacts_refresh_pending: bool,
    /// Whether `Event::ContactsLoading(true)` was last emitted, so it only sends on change.
    shown_contacts_loading: bool,
    /// The last chat list from imsg, newest first.
    chats: Vec<Chat>,
    /// Handle to name, learned from messages' `sender_name` and 1:1 chats' `contact_name`, for
    /// titling unnamed groups and identifying known contacts.
    names: HashMap<String, String>,
    /// Latest formatted message preview per listed chat, surviving `chat_cache` LRU eviction.
    chat_previews: HashMap<i64, ChatPreview>,
    /// The chat list last emitted, so an unchanged one is not sent again. `None` until the
    /// first, so even an empty first list reaches the window.
    shown: Option<Vec<ChatView>>,
    /// The highest row id delivered by the global watch stream. Used for live freshness checks
    /// and resubscription so per-chat history reads cannot advance the watch cursor past
    /// undelivered watch rows in other chats.
    watch_rowid: Option<i64>,
    /// The highest row id seen in `messages.history` or `messages.after` batches. Seeds
    /// `since_rowid` if the link reconnects before the first live watch row arrives, and anchors
    /// new sends so already-seen historical rows cannot match as their echoes.
    seeded_rowid: Option<i64>,
    open: Option<Open>,
    /// Virtual direct-compose state when starting a new 1:1 chat.
    direct: Option<Direct>,
    /// Recently closed live-tail chats kept in memory for instant reopening.
    chat_cache: ChatCache,
    /// Closed chat ids to warm in `ChatCache` when idle, in priority order.
    prefetch_targets: Vec<i64>,
    /// Bumped whenever `chat_cache` is invalidated so late prefetch answers are discarded.
    prefetch_epoch: u64,
    /// Currently running background `messages.history` prefetch, if any.
    prefetch_in_flight: Option<InFlightPrefetch>,
    /// Chats whose last prefetch failed; cleared on cache invalidation or a fresh `chats.list`.
    prefetch_failed: HashSet<i64>,
    /// Chat id (and optional anchor) waiting on `chats.get` to open when absent from `chats`.
    pending_open: Option<PendingOpen>,
    /// Whether this link's imsg lists `chats.get`, which an older one may not.
    chats_get: bool,
    /// Whether this link's imsg lists `messages.search`.
    messages_search: bool,
    /// Whether this link's imsg lists `messages.after`.
    messages_after: bool,
    /// Whether this link's imsg lists `message.send_status`.
    has_send_status: bool,
    /// Monotonic counter for `message.send_status` requests so stale answers are dropped.
    send_status_seq: u64,
    /// Single in-flight `message.send_status` query, if any.
    send_status_in_flight: Option<InFlightSendStatus>,
    /// Current target and next scheduled poll for `message.send_status`.
    send_status_poll: Option<SendStatusPoll>,
    /// Last known delivery receipts across chat switches; cleared on reconnect.
    delivery_cache: DeliveryCache,
    /// Monotonic counter for `messages.search` requests so late answers are ignored.
    search_seq: u64,
    /// The in-flight search's sequence number and trimmed query, if any.
    active_search: Option<(u64, String)>,
    /// Chats a new row named that the list does not hold, until their fetch is answered.
    held: HashMap<i64, Held>,
    /// Monotonic counter for `chats.get` requests so stale answers are ignored.
    chats_get_seq: u64,
    /// Active in-flight `chats.get` per chat id -> its sequence number, preventing duplicate
    /// fetches and letting stale responses be dropped.
    chats_getting: HashMap<i64, u64>,
    /// How many chats have been opened, which numbers each opening.
    opened: u64,
    /// The conversation last emitted, so an unchanged one is not sent again.
    shown_conversation: Option<ConversationView>,
    /// The direct conversation last emitted, so an unchanged one is not sent again.
    shown_direct: Option<DirectConversationView>,
    /// Monotonic counter for `chats.list` requests so out-of-order stale lists cannot overwrite
    /// newer ones.
    chats_list_seq: u64,
    /// Highest `chats.list` sequence number already applied to `chats`.
    applied_chats_list_seq: u64,
    /// `chats.list` requests not yet answered.
    lists_waiting: usize,
    /// When the chat list is fetched again; moved on whenever one is asked for.
    next_refresh: Option<Instant>,
    /// Sends whose stored row has not taken their place, oldest first. Kept apart from `Open` so
    /// that a send outlives switching chats and every send in flight is in one list when the link
    /// goes.
    sends: Vec<Outgoing>,
    /// How many messages the window has asked to send, which numbers each one.
    sent: u64,
    /// The user's own new rows that a send in flight could still claim, oldest first.
    echoes: Vec<Echo>,
    /// imsg said this link's send lane is blocked: no send is offered, and the link restarts once
    /// no send waits on it.
    blocked: bool,
    /// The Messages attachments folder on the machine imsg runs on, from the last startup
    /// `status`; `None` when it named no database. Only files in it are opened.
    attachments_dir: Option<PathBuf>,
    /// Holds attachments copied from the Mac.
    cache_dir: PathBuf,
    /// Attachments being copied or opened, by message id and index, each with its size as imsg
    /// gave it, for the progress shown. Opening one again waits for it to end rather than copy it
    /// twice.
    opening: HashMap<(i64, usize), Option<u64>>,
    /// Session-wide photo preview states, concurrency slots, and priority queue.
    previews: PreviewQueue,
    /// Remote temp directories whose cleanup was deferred while the link was down.
    deferred_cleanups: VecDeque<StagedFile>,
}

/// A photo preview waiting for one of the runner's `MAX_CONCURRENT_PREVIEWS` slots.
struct QueuedPreview {
    job: PreviewJob,
    chat_id: i64,
    /// True when queued from opening or clicking in the open chat, so leaving the chat before it
    /// starts drops it; false for live arrivals, which finish even for closed chats.
    from_open_chat: bool,
    clicked: bool,
    /// `(created_at, message_id, index)` for ordering unclicked auto-prefetches newest message
    /// first, then attachment index ascending.
    order: (Timestamp, i64, usize),
}

impl QueuedPreview {
    fn auto_key(&self) -> (Reverse<Timestamp>, Reverse<i64>, usize) {
        (Reverse(self.order.0), Reverse(self.order.1), self.order.2)
    }
}

struct PreviewTarget<'a> {
    chat_id: i64,
    message_id: i64,
    message_guid: &'a str,
    created_at: Timestamp,
    index: usize,
    attachment: &'a Attachment,
}

struct PreviewMessage<'a> {
    chat_id: i64,
    id: i64,
    guid: &'a str,
    created_at: Timestamp,
    unsent: bool,
    attachments: &'a [Attachment],
}

/// Tracks photo preview states across the session and schedules at most two conversions at once.
struct PreviewQueue {
    config: Option<PreviewSettings>,
    states: HashMap<(i64, usize), PreviewState>,
    in_flight: Vec<(i64, usize)>,
    queue: VecDeque<QueuedPreview>,
}

impl PreviewQueue {
    fn new(config: Option<PreviewSettings>) -> Self {
        Self {
            config,
            states: HashMap::new(),
            in_flight: Vec::new(),
            queue: VecDeque::new(),
        }
    }

    fn schedule_message_auto(
        &mut self,
        msg: &PreviewMessage<'_>,
        attachments_dir: Option<&Path>,
        cache_dir: &Path,
        from_open_chat: bool,
    ) {
        let Some(settings) = self.config else {
            return;
        };
        if msg.unsent {
            return;
        }
        for (index, attachment) in msg.attachments.iter().enumerate() {
            if !is_photo(attachment)
                || attachment
                    .total_bytes
                    .is_none_or(|b| b > settings.prefetch_max_bytes)
                || self.states.contains_key(&(msg.id, index))
            {
                continue;
            }
            let target = PreviewTarget {
                chat_id: msg.chat_id,
                message_id: msg.id,
                message_guid: msg.guid,
                created_at: msg.created_at,
                index,
                attachment,
            };
            self.enqueue_validated(&target, attachments_dir, cache_dir, from_open_chat, false);
        }
    }

    fn load_clicked(
        &mut self,
        target: &PreviewTarget<'_>,
        attachments_dir: Option<&Path>,
        cache_dir: &Path,
        out: &mut Vec<Effect>,
    ) {
        if self.config.is_none() || !is_photo(target.attachment) {
            return;
        }
        let key = (target.message_id, target.index);
        if self.in_flight.contains(&key) {
            return;
        }
        if let Some(pos) = self
            .queue
            .iter()
            .position(|item| (item.job.message_id, item.job.index) == key)
        {
            if let Some(mut item) = self.queue.remove(pos) {
                item.clicked = true;
                self.queue.push_front(item);
            }
            return;
        }
        if matches!(self.states.get(&key), Some(PreviewState::Ready(_))) {
            return;
        }
        self.enqueue_validated(target, attachments_dir, cache_dir, true, true);
        self.pump(out);
    }

    fn enqueue_validated(
        &mut self,
        target: &PreviewTarget<'_>,
        attachments_dir: Option<&Path>,
        cache_dir: &Path,
        from_open_chat: bool,
        clicked: bool,
    ) {
        let key = (target.message_id, target.index);
        match validate_attachment(target.attachment, attachments_dir) {
            Ok((remote, _)) => {
                self.states.insert(key, PreviewState::Loading);
                let job = PreviewJob {
                    message_id: target.message_id,
                    index: target.index,
                    remote,
                    dest: preview_cache_path(cache_dir, target.message_guid, target.index),
                };
                let item = QueuedPreview {
                    job,
                    chat_id: target.chat_id,
                    from_open_chat,
                    clicked,
                    order: (target.created_at, target.message_id, target.index),
                };
                if clicked {
                    self.queue.push_front(item);
                } else {
                    self.insert_auto(item);
                }
            }
            Err(err) => {
                self.states
                    .insert(key, PreviewState::Failed(err.to_string()));
            }
        }
    }

    fn insert_auto(&mut self, item: QueuedPreview) {
        let is_live = !item.from_open_chat && !item.clicked;
        let key = item.auto_key();
        let pos = self
            .queue
            .iter()
            .position(|existing| !existing.clicked && existing.auto_key() > key);
        match pos {
            Some(at) => self.queue.insert(at, item),
            None => self.queue.push_back(item),
        }
        if is_live {
            self.trim_live_queue();
        }
    }

    /// Drops the oldest queued background live-arrival previews past `MAX_QUEUED_LIVE_PREVIEWS`.
    fn trim_live_queue(&mut self) {
        let mut live_count = self
            .queue
            .iter()
            .filter(|item| !item.from_open_chat && !item.clicked)
            .count();
        while live_count > MAX_QUEUED_LIVE_PREVIEWS {
            let Some(pos) = self
                .queue
                .iter()
                .rposition(|item| !item.from_open_chat && !item.clicked)
            else {
                break;
            };
            if let Some(dropped) = self.queue.remove(pos) {
                let key = (dropped.job.message_id, dropped.job.index);
                if matches!(self.states.get(&key), Some(PreviewState::Loading)) {
                    self.states.remove(&key);
                }
            }
            live_count -= 1;
        }
    }

    fn evict_ready(&mut self, keys: &[(i64, usize)]) {
        for key in keys {
            if matches!(self.states.get(key), Some(PreviewState::Ready(_))) {
                self.states.remove(key);
            }
        }
    }

    fn ready_paths(&self) -> Vec<((i64, usize), PathBuf)> {
        self.states
            .iter()
            .filter_map(|(&key, state)| match state {
                PreviewState::Ready(path) => Some((key, path.clone())),
                _ => None,
            })
            .collect()
    }

    fn ready_path(&self, message_id: i64, index: usize) -> Option<&Path> {
        match self.states.get(&(message_id, index)) {
            Some(PreviewState::Ready(path)) => Some(path.as_path()),
            _ => None,
        }
    }

    fn pump(&mut self, out: &mut Vec<Effect>) {
        while self.in_flight.len() < MAX_CONCURRENT_PREVIEWS {
            let Some(item) = self.queue.pop_front() else {
                break;
            };
            self.in_flight.push((item.job.message_id, item.job.index));
            out.push(Effect::ConvertPreview(item.job));
        }
    }

    fn finish(&mut self, outcome: PreviewOutcome, out: &mut Vec<Effect>) {
        let key = (outcome.message_id, outcome.index);
        let Some(pos) = self.in_flight.iter().position(|&active| active == key) else {
            return;
        };
        self.in_flight.swap_remove(pos);
        let state = match outcome.result {
            Ok(path) => PreviewState::Ready(path),
            Err(reason) => PreviewState::Failed(reason),
        };
        self.states.insert(key, state);
        self.pump(out);
    }

    fn drop_open_chat(&mut self, chat_id: i64) {
        self.drop_queued_where(|item| item.from_open_chat && item.chat_id == chat_id);
    }

    fn drop_queued_message(&mut self, message_id: i64) {
        self.drop_queued_where(|item| item.job.message_id == message_id);
    }

    fn drop_queued_where(&mut self, mut drop_if: impl FnMut(&QueuedPreview) -> bool) {
        self.queue.retain(|item| {
            let drop = drop_if(item);
            if drop {
                let key = (item.job.message_id, item.job.index);
                if matches!(self.states.get(&key), Some(PreviewState::Loading)) {
                    self.states.remove(&key);
                }
            }
            !drop
        });
    }
}

impl State {
    pub(crate) fn new(config: StateConfig) -> Self {
        Self {
            timing: config.timing,
            read_only: config.read_only,
            remote: config.remote,
            seen: config.seen,
            phase: Phase::Starting,
            tries: 0,
            connected_at: None,
            relinked: false,
            db_retries: Vec::new(),
            db_tries: 0,
            contacts: Contacts::Unknown,
            contacts_refresh_pending: false,
            shown_contacts_loading: false,
            chats: Vec::new(),
            names: HashMap::new(),
            chat_previews: HashMap::new(),
            shown: None,
            watch_rowid: None,
            seeded_rowid: None,
            open: None,
            direct: None,
            chat_cache: ChatCache::default(),
            prefetch_targets: Vec::new(),
            prefetch_epoch: 0,
            prefetch_in_flight: None,
            prefetch_failed: HashSet::new(),
            pending_open: None,
            chats_get: false,
            messages_search: false,
            messages_after: false,
            has_send_status: false,
            send_status_seq: 0,
            send_status_in_flight: None,
            send_status_poll: None,
            delivery_cache: DeliveryCache::default(),
            search_seq: 0,
            active_search: None,
            held: HashMap::new(),
            chats_get_seq: 0,
            chats_getting: HashMap::new(),
            opened: 0,
            shown_conversation: None,
            shown_direct: None,
            chats_list_seq: 0,
            applied_chats_list_seq: 0,
            lists_waiting: 0,
            next_refresh: None,
            sends: Vec::new(),
            sent: 0,
            echoes: Vec::new(),
            blocked: false,
            attachments_dir: None,
            cache_dir: config.cache_dir,
            opening: HashMap::new(),
            previews: PreviewQueue::new(config.previews),
            deferred_cleanups: VecDeque::new(),
        }
    }

    /// Drains all remaining staged remote directories awaiting cleanup so shutdown can sweep them.
    pub(crate) fn take_pending_cleanups(&mut self) -> Vec<StagedFile> {
        let mut out: Vec<StagedFile> = self.deferred_cleanups.drain(..).collect();
        for send in &mut self.sends {
            if let Some(staged) = send.attachment.as_mut().and_then(|att| att.staged.take())
                && staged.cleanup_dir.is_some()
            {
                out.push(staged);
            }
        }
        out
    }

    pub(crate) fn ready_preview_paths(&self) -> Vec<((i64, usize), PathBuf)> {
        self.previews.ready_paths()
    }

    pub(crate) fn ready_preview_path(&self, message_id: i64, index: usize) -> Option<&Path> {
        self.previews.ready_path(message_id, index)
    }

    /// A session's first effects: start the link and say so.
    pub(crate) fn start(&mut self, _now: Now) -> Vec<Effect> {
        self.phase = Phase::Starting;
        vec![
            Effect::StartLink,
            Effect::Emit(Event::Link(LinkState::Connecting)),
        ]
    }

    pub(crate) fn handle(&mut self, input: Input, now: Now) -> Vec<Effect> {
        let mut out = Vec::new();
        let quiet = matches!(input, Input::Tick | Input::FetchProgress { .. });
        match input {
            Input::LinkStarted => {
                self.phase = Phase::Checking;
                out.push(request("status", None, Tag::Status(StatusFor::Startup)));
            }
            Input::SpawnFailed { not_found: true } => {
                // A missing program does not appear on a retry. Over ssh the program is ssh: imsg
                // missing on the Mac shows as the remote shell's exit instead.
                let reason = if self.remote {
                    FailReason::SshNotFound
                } else {
                    FailReason::ImsgNotFound
                };
                self.fail(reason, now, &mut out);
            }
            Input::SpawnFailed { not_found: false } => self.retry_later(now, &mut out),
            Input::Link(LinkEvent::Ended {
                exit, stderr_tail, ..
            }) => {
                // A link the state stopped ends too, and before `LinkStarted` no link it wants
                // exists yet: only losing one it still wanted retries.
                if !matches!(
                    self.phase,
                    Phase::Starting | Phase::Retrying { .. } | Phase::Failed
                ) {
                    let connected = self.connected_at.is_some();
                    match fatal_exit(self.remote, connected, exit, stderr_tail) {
                        Some(reason) => self.fail(reason, now, &mut out),
                        None => self.retry_later(now, &mut out),
                    }
                }
            }
            Input::Link(LinkEvent::Response { tag, result }) => {
                self.response(tag, result, now, &mut out);
            }
            Input::Tick => self.tick(now, &mut out),
            Input::Action(action) => self.action(&action, now, &mut out),
            Input::Link(LinkEvent::Notification(notification)) => {
                self.notification(notification, now, &mut out);
            }
            Input::RequestFailed { tag, .. } => self.not_sent(tag, now, &mut out),
            Input::FetchProgress {
                message_id,
                index,
                done,
            } => self.fetch_progress(message_id, index, done, &mut out),
            Input::Fetch(outcome) => self.fetched(outcome, &mut out),
            Input::Opened {
                message_id,
                index,
                result,
            } => self.attachment_opened(message_id, index, result, &mut out),
            Input::Preview(outcome) => self.previews.finish(outcome, &mut out),
            Input::Staged(outcome) => self.staged(outcome, &mut out),
            Input::PreviewsEvicted(keys) => self.previews.evict_ready(&keys),
            Input::SeenChanged(other) => {
                if self.seen.merge(&other) {
                    self.emit_chats(&mut out);
                }
            }
        }
        self.pump_send_status(now, &mut out);
        self.pump_prefetch(&mut out);
        // Neither a tick nor a copy's progress changes what the conversation shows, and building it
        // for each would cost more than the check saves.
        if !quiet {
            self.emit_conversation(&mut out);
            self.emit_direct(&mut out);
        }
        out
    }

    fn action(&mut self, action: &Action, now: Now, out: &mut Vec<Effect>) {
        match action {
            Action::OpenChat { chat_id } => self.open_chat(*chat_id, out),
            Action::OpenChatAt {
                chat_id,
                message_id,
                at,
            } => self.open_chat_at(*chat_id, *message_id, *at, out),
            Action::CloseChat => {
                self.pending_open = None;
                self.close_direct(out);
                if self.open.is_some() {
                    self.stash_open();
                    self.shown_conversation = None;
                    out.push(Effect::Emit(Event::Conversation(None)));
                }
            }
            Action::StartDirect { to } => self.start_direct(to, out),
            Action::CloseDirect => self.close_direct(out),
            Action::LoadOlder => self.load_older(out),
            Action::LoadNewer => self.load_newer(now, out),
            Action::JumpToLatest => self.jump_to_latest(out),
            Action::Seen { chat_id } => self.mark_seen(*chat_id, out),
            Action::SendText { text } => self.send_text(text, now, out),
            Action::SendAttachment { path, text } => {
                self.send_attachment(path, text.as_deref(), now, out);
            }
            Action::Reconnect => self.reconnect_now(out),
            Action::OpenAttachment { message_id, index } => {
                self.open_attachment(*message_id, *index, out);
            }
            Action::LoadPreview { message_id, index } => {
                self.load_preview(*message_id, *index, out);
            }
            Action::SearchMessages { query, chat_id } => {
                self.search_messages(query, *chat_id, out);
            }
            Action::ClearSearch => self.clear_search(),
            Action::PrefetchChats { chat_ids } => self.set_prefetch_targets(chat_ids),
        }
    }

    /// Starts the link now: the try that was waiting goes at once, and after a failure the user
    /// may since have fixed, the next try does. A link already starting or up has nothing to skip.
    fn reconnect_now(&mut self, out: &mut Vec<Effect>) {
        match self.phase {
            Phase::Retrying { .. } => {}
            Phase::Failed => self.tries = self.tries.saturating_add(1),
            Phase::Starting | Phase::Checking | Phase::Subscribing | Phase::Connected => return,
        }
        self.phase = Phase::Starting;
        out.push(Effect::StartLink);
        out.push(Effect::Emit(Event::Link(LinkState::Reconnecting {
            attempt: self.tries,
            retry_in: Duration::ZERO,
        })));
    }

    /// Whether a send can go out now. Over a link that is not connected it would only fail or be
    /// queued, and nothing may send later on its own.
    fn can_send(&self) -> bool {
        self.phase == Phase::Connected && !self.read_only && !self.blocked
    }

    /// Sends to the open chat (or virtual direct conversation), showing the message at once as
    /// sending. When the session cannot send now, the message shows as not sent instead: the
    /// window let go of the text on Enter, so the row is where the user finds it to copy back, and
    /// nothing sends it later on its own.
    fn send_text(&mut self, text: &str, now: Now, out: &mut Vec<Effect>) {
        // Only this check trims: imsg gets the text as typed. A read-only window offers no send,
        // so it has no typed text to keep.
        if text.trim().is_empty() || self.read_only {
            return;
        }
        let sending = self.can_send();
        let (target, chat_guid, direct_to, params, reset_to_live) = if let Some(open) = &self.open {
            (
                SendTarget::Chat(open.chat_id),
                open.guid.clone(),
                None,
                json!({"chat_guid": open.guid, "text": text}),
                open.has_newer,
            )
        } else if let Some(direct) = &self.direct {
            (
                SendTarget::Direct(direct.to.clone()),
                String::new(),
                Some(direct.to.clone()),
                json!({"to": direct.to, "text": text}),
                false,
            )
        } else {
            return;
        };
        self.sent += 1;
        let local = self.sent;
        let chat_target = match &target {
            SendTarget::Chat(chat_id) => Some(*chat_id),
            SendTarget::Direct(_) => None,
        };
        self.sends.push(Outgoing {
            local,
            target,
            chat_guid,
            direct_to,
            text: text.to_owned(),
            state: if sending {
                SendState::Sending
            } else {
                SendState::NotSent
            },
            at: now.wall,
            id: None,
            after: self.watch_rowid.max(self.seeded_rowid),
            attachment: None,
        });
        if sending {
            out.push(request("send", Some(params), Tag::Send { local }));
        }
        if reset_to_live {
            self.jump_to_latest(out);
        }
        if sending
            && let Some(chat_id) = chat_target
            && self.refresh_chat_preview_for_chat(chat_id)
        {
            self.emit_chats(out);
        }
    }

    /// Stages a local file (and optional caption) for `send` to the open or virtual direct chat.
    /// When the session cannot send now, shows the row as `NotSent` without staging.
    fn send_attachment(
        &mut self,
        path: &Path,
        text: Option<&str>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        if self.read_only {
            return;
        }
        let sending = self.can_send();
        let (target, chat_guid, direct_to, reset_to_live) = if let Some(open) = &self.open {
            (
                SendTarget::Chat(open.chat_id),
                open.guid.clone(),
                None,
                open.has_newer,
            )
        } else if let Some(direct) = &self.direct {
            (
                SendTarget::Direct(direct.to.clone()),
                String::new(),
                Some(direct.to.clone()),
                false,
            )
        } else {
            return;
        };
        let caption = text.filter(|t| !t.trim().is_empty()).unwrap_or("");
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "attachment".to_owned());
        let bytes = std::fs::metadata(path).ok().map(|meta| meta.len());
        let kind = attachment_kind_for_path(path);
        self.sent += 1;
        let local = self.sent;
        let chat_target = match &target {
            SendTarget::Chat(chat_id) => Some(*chat_id),
            SendTarget::Direct(_) => None,
        };
        self.sends.push(Outgoing {
            local,
            target,
            chat_guid,
            direct_to,
            text: caption.to_owned(),
            state: if sending {
                SendState::Uploading
            } else {
                SendState::NotSent
            },
            at: now.wall,
            id: None,
            after: self.watch_rowid.max(self.seeded_rowid),
            attachment: Some(OutgoingAttachment {
                name,
                bytes,
                kind,
                staged: None,
            }),
        });
        if sending {
            out.push(Effect::StageUpload(StageJob {
                local,
                path: path.to_path_buf(),
            }));
        }
        if reset_to_live {
            self.jump_to_latest(out);
        }
        if sending
            && let Some(chat_id) = chat_target
            && self.refresh_chat_preview_for_chat(chat_id)
        {
            self.emit_chats(out);
        }
    }

    /// Dispatches `send` once staging succeeds, or marks the row `NotSent` and schedules remote
    /// cleanup if the link dropped or became blocked while uploading.
    fn staged(&mut self, outcome: StageOutcome, out: &mut Vec<Effect>) {
        let StageOutcome { local, result } = outcome;
        let mut failed_chat = None;
        match result {
            Ok(staged) => {
                let can_dispatch = self.can_send();
                let mut dispatched = false;
                let chats = &self.chats;
                let open = self.open.as_ref();
                if let Some(send) = self
                    .sends
                    .iter_mut()
                    .find(|send| send.local == local && send.state == SendState::Uploading)
                {
                    let target_params = if can_dispatch {
                        match &send.target {
                            SendTarget::Chat(chat_id) => {
                                if send.chat_guid.is_empty()
                                    && let Some(guid) = chats
                                        .iter()
                                        .find(|c| c.id == *chat_id && !c.guid.is_empty())
                                        .map(|c| c.guid.as_str())
                                        .or_else(|| {
                                            open.filter(|o| {
                                                o.chat_id == *chat_id && !o.guid.is_empty()
                                            })
                                            .map(|o| o.guid.as_str())
                                        })
                                {
                                    guid.clone_into(&mut send.chat_guid);
                                }
                                if send.chat_guid.is_empty() {
                                    send.direct_to.as_ref().map(|to| {
                                        json!({
                                            "to": to,
                                            "file": staged.remote_path,
                                        })
                                    })
                                } else {
                                    Some(json!({
                                        "chat_guid": send.chat_guid,
                                        "file": staged.remote_path,
                                    }))
                                }
                            }
                            SendTarget::Direct(to) => Some(json!({
                                "to": to,
                                "file": staged.remote_path,
                            })),
                        }
                    } else {
                        None
                    };
                    if let Some(mut params) = target_params {
                        send.state = SendState::Sending;
                        if !send.text.trim().is_empty() {
                            params["text"] = send.text.clone().into();
                        }
                        if let Some(att) = send.attachment.as_mut() {
                            att.staged = Some(staged.clone());
                        }
                        out.push(request("send", Some(params), Tag::Send { local }));
                        dispatched = true;
                    } else {
                        send.state = SendState::NotSent;
                        if let SendTarget::Chat(chat_id) = send.target {
                            failed_chat = Some(chat_id);
                        }
                    }
                }
                if !dispatched && staged.cleanup_dir.is_some() {
                    if self.phase == Phase::Connected {
                        out.push(Effect::CleanupStaged(staged));
                    } else {
                        self.defer_cleanup(staged);
                    }
                }
            }
            Err(_) => {
                if let Some(send) = self
                    .sends
                    .iter_mut()
                    .find(|send| send.local == local && send.state == SendState::Uploading)
                {
                    send.state = SendState::NotSent;
                    if let SendTarget::Chat(chat_id) = send.target {
                        failed_chat = Some(chat_id);
                    }
                    out.push(Effect::Emit(Event::Notice(Notice::UploadFailed)));
                }
            }
        }
        if let Some(chat_id) = failed_chat
            && self.refresh_chat_preview_for_chat(chat_id)
        {
            self.emit_chats(out);
        }
    }

    fn defer_cleanup(&mut self, staged: StagedFile) {
        if staged.cleanup_dir.is_none() {
            return;
        }
        while self.deferred_cleanups.len() >= MAX_DEFERRED_CLEANUPS {
            self.deferred_cleanups.pop_front();
        }
        self.deferred_cleanups.push_back(staged);
    }

    fn flush_deferred_cleanups(&mut self, out: &mut Vec<Effect>) {
        for staged in self.deferred_cleanups.drain(..) {
            out.push(Effect::CleanupStaged(staged));
        }
    }

    /// How a send ended, from imsg's answer.
    fn send_answered(
        &mut self,
        local: u64,
        result: Result<Value, RpcError>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        let Some(send) = self.sends.iter_mut().find(|send| send.local == local) else {
            return;
        };
        // A send the link's end already settled keeps that outcome.
        if send.state != SendState::Sending {
            return;
        }
        let target_chat = match send.target {
            SendTarget::Chat(chat_id) => Some(chat_id),
            SendTarget::Direct(_) => None,
        };
        let mut direct_succeeded: Option<(String, Option<String>)> = None;
        let staged = send.attachment.as_mut().and_then(|att| att.staged.take());
        match result.map(serde_json::from_value::<SendResult>) {
            Ok(Ok(SendResult {
                ok: true,
                id,
                chat_guid,
                ..
            })) => {
                send.state = SendState::Sent;
                send.id = id;
                if let SendTarget::Direct(to) = &send.target {
                    direct_succeeded = Some((to.clone(), chat_guid));
                }
            }
            Err(error) if error.code == LANE_BLOCKED => {
                send.state = SendState::NotSent;
                // Every send queued behind the one that blocked the lane is refused too, and the
                // window needs telling only once per link.
                if !self.blocked {
                    self.blocked = true;
                    out.push(Effect::Emit(Event::Notice(Notice::SendBlocked)));
                }
            }
            Err(error) if error.retry_safe() == Some(true) => send.state = SendState::NotSent,
            // An answer short of a clear yes, or an error that does not rule the send out, may
            // still hide a message that went out.
            _ => send.state = SendState::MaybeSent,
        }
        if let Some((to, chat_guid)) = &direct_succeeded
            && let Some(guid) = named(chat_guid.as_deref())
            && let Some(direct) = self.direct.as_mut().filter(|d| handles_match(&d.to, to))
        {
            direct.created_guid = Some(guid.to_owned());
        }
        // `imsg` copies the staged file synchronously before AppleScript runs, so cleanup can run
        // immediately once `send` returns.
        if let Some(staged) = staged
            && staged.cleanup_dir.is_some()
        {
            out.push(Effect::CleanupStaged(staged));
        }
        self.settle_sends(now, out);
        if let Some(chat_id) = target_chat
            && self.refresh_chat_preview_for_chat(chat_id)
        {
            self.emit_chats(out);
        }
        if direct_succeeded.is_some() {
            self.try_transition_direct_from_chats(out);
            // Always request a fresh `chats.list` even if an earlier periodic list is in flight:
            // `chats_list_seq` guarantees out-of-order older lists cannot overwrite this one.
            if self.direct.is_some() && self.phase == Phase::Connected {
                self.list_chats(now, out);
            }
        }
    }

    /// A send the runner could not hand to a link: none was running, or it had ended before the
    /// write, so nothing reached imsg.
    fn send_not_taken(&mut self, local: u64, now: Now, out: &mut Vec<Effect>) {
        let mut cleanup = None;
        let mut target_chat = None;
        if let Some(send) = self
            .sends
            .iter_mut()
            .find(|send| send.local == local && send.state == SendState::Sending)
        {
            send.state = SendState::NotSent;
            if let SendTarget::Chat(chat_id) = send.target {
                target_chat = Some(chat_id);
            }
            cleanup = send.attachment.as_mut().and_then(|att| att.staged.take());
        }
        if let Some(staged) = cleanup
            && staged.cleanup_dir.is_some()
        {
            if self.phase == Phase::Connected {
                out.push(Effect::CleanupStaged(staged));
            } else {
                self.defer_cleanup(staged);
            }
        }
        self.settle_sends(now, out);
        if let Some(chat_id) = target_chat
            && self.refresh_chat_preview_for_chat(chat_id)
        {
            self.emit_chats(out);
        }
    }

    /// After a send's outcome changed: a send whose stored row is already here gives way to it,
    /// the rest claim echoes, and a blocked link restarts once nothing waits on it.
    fn settle_sends(&mut self, now: Now, out: &mut Vec<Effect>) {
        let mut transition_chat = None;
        let direct_to = self.direct.as_ref().map(|d| d.to.clone());
        let open = self.open.as_ref();
        let chat_cache = &self.chat_cache;
        let echoes = &mut self.echoes;
        self.sends.retain(|send| {
            let Some(id) = send.id else {
                return true;
            };
            if let Some(at) = echoes.iter().position(|echo| echo.id == id) {
                let echo = echoes.remove(at);
                if direct_to
                    .as_deref()
                    .is_some_and(|to| send.is_direct_for(to))
                {
                    transition_chat.get_or_insert(echo.chat_id);
                }
                return false;
            }
            match send.target {
                SendTarget::Chat(chat_id) => {
                    !open.is_some_and(|open| {
                        open.chat_id == chat_id && open.messages.iter().any(|m| m.id == id)
                    }) && !chat_cache.contains_message(chat_id, id)
                }
                SendTarget::Direct(_) => true,
            }
        });
        let echo_chat = self.claim_echoes();
        if let Some(chat_id) = transition_chat.or(echo_chat) {
            self.transition_direct_to_chat(chat_id, now, out);
        }
        self.unblock(now, out);
    }

    /// Lets each send waiting on its echo take the first own row that can be it, oldest send
    /// first, so one row settles one send. Then drops the rows that no send still waiting on an
    /// answer could claim. Returns a chat id to transition into when an echo settles a direct send.
    fn claim_echoes(&mut self) -> Option<i64> {
        let mut direct_chat_id = None;
        let direct_to = self.direct.as_ref().map(|d| d.to.clone());
        let chats = &self.chats;
        let direct = self.direct.as_ref();
        let echoes = &mut self.echoes;
        self.sends.retain(|send| {
            if !send.waits_for_echo() {
                return true;
            }
            match echoes
                .iter()
                .position(|echo| send.could_be(echo, chats, direct))
            {
                Some(at) => {
                    let echo = echoes.remove(at);
                    if direct_to
                        .as_deref()
                        .is_some_and(|to| send.is_direct_for(to))
                    {
                        direct_chat_id.get_or_insert(echo.chat_id);
                    }
                    false
                }
                None => true,
            }
        });
        let sends = &self.sends;
        self.echoes.retain(|echo| {
            sends
                .iter()
                .any(|send| send.state == SendState::Sending && send.could_be(echo, chats, direct))
        });
        direct_chat_id
    }

    /// A new row may be what a send was waiting for: its stored row, by the id its answer named,
    /// or else its echo, by text. Returns the row's `chat_id` when it settles an active direct
    /// send so the session can transition into the real chat.
    fn row_for_sends(&mut self, row: &Message, fresh: bool) -> Option<i64> {
        let matched_direct = self.direct.as_ref().is_some_and(|direct| {
            self.sends
                .iter()
                .any(|send| send.is_direct_for(&direct.to) && send.id == Some(row.id))
        });
        let before = self.sends.len();
        self.sends.retain(|send| send.id != Some(row.id));
        if matched_direct {
            return Some(row.chat_id);
        }
        // A row seen before, as after a resubscribe, already had its chance to settle a send.
        if self.sends.len() < before || !fresh || !row.is_from_me {
            return None;
        }
        self.echoes.push(Echo {
            id: row.id,
            chat_id: row.chat_id,
            text: clean_text(row.text.as_deref()).trim().to_owned(),
            has_attachment: !row.attachments.is_empty(),
        });
        self.claim_echoes()
    }

    /// Restarts a link whose send lane is blocked once no send waits on its answer: stopping the
    /// link sooner would turn an answer still to come into "may have sent".
    fn unblock(&mut self, now: Now, out: &mut Vec<Effect>) {
        if !self.blocked
            || self
                .sends
                .iter()
                .any(|send| send.state == SendState::Sending)
        {
            return;
        }
        out.push(Effect::StopLink);
        let previews_changed = self.link_gone(now, out);
        // At once: the link did not fail, and a send into the old lane would fail the same way.
        self.phase = Phase::Starting;
        out.push(Effect::StartLink);
        out.push(Effect::Emit(Event::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: Duration::ZERO,
        })));
        if previews_changed {
            self.emit_chats(out);
        }
    }

    /// The chat's newest message is on screen: its dot clears, and the other windows learn of it
    /// through the saved file.
    fn mark_seen(&mut self, chat_id: i64, out: &mut Vec<Effect>) {
        let Some(chat) = self.chats.iter().find(|chat| chat.id == chat_id) else {
            return;
        };
        // Without a time there is nothing to compare later messages against.
        let Some(last) = chat.last_message_at else {
            return;
        };
        if self.seen.record(&chat.guid, last) {
            out.push(Effect::WriteSeen(self.seen.clone()));
            self.emit_chats(out);
        }
    }

    /// Opens attachment `index` of loaded message `message_id`: where it is when imsg runs here,
    /// from a copy in the cache when imsg runs on the Mac. One not loaded, or already on its way,
    /// is left alone.
    fn open_attachment(&mut self, message_id: i64, index: usize, out: &mut Vec<Effect>) {
        if self.opening.contains_key(&(message_id, index)) {
            return;
        }
        let Some((guid, attachment)) = self.open.as_ref().and_then(|open| {
            let message = open.messages.iter().find(|m| m.id == message_id)?;
            if message.unsent {
                return None;
            }
            Some((
                message.guid.clone(),
                message.attachments.get(index)?.clone(),
            ))
        }) else {
            return;
        };
        let failed = |error| attachment_event(message_id, index, AttachmentState::Failed(error));
        let (original, path) =
            match validate_attachment(&attachment, self.attachments_dir.as_deref()) {
                Ok(validated) => validated,
                Err(error) => {
                    out.push(failed(error));
                    return;
                }
            };
        self.opening
            .insert((message_id, index), attachment.total_bytes);
        if !self.remote {
            out.push(Effect::Open {
                message_id,
                index,
                path,
            });
            return;
        }
        // The sender's name for the file keeps its extension, which a viewer goes by; the Mac's
        // own name for it is next best.
        let name = named(attachment.transfer_name.as_deref())
            .or_else(|| original.rsplit('/').next())
            .unwrap_or_default();
        let dest = cache_path(&self.cache_dir, &guid, index, name);
        out.push(attachment_event(
            message_id,
            index,
            AttachmentState::Fetching {
                done: 0,
                total: attachment.total_bytes,
            },
        ));
        out.push(Effect::Fetch(FetchJob {
            message_id,
            index,
            remote: original,
            dest,
        }));
    }

    fn fetch_progress(&self, message_id: i64, index: usize, done: u64, out: &mut Vec<Effect>) {
        if let Some(&total) = self.opening.get(&(message_id, index)) {
            out.push(attachment_event(
                message_id,
                index,
                AttachmentState::Fetching { done, total },
            ));
        }
    }

    /// A finished copy opens; a failed one ends the attachment's turn.
    fn fetched(&mut self, outcome: FetchOutcome, out: &mut Vec<Effect>) {
        let FetchOutcome {
            message_id,
            index,
            result,
        } = outcome;
        if !self.opening.contains_key(&(message_id, index)) {
            return;
        }
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.messages.iter().any(|m| m.id == message_id && m.unsent))
        {
            self.opening.remove(&(message_id, index));
            return;
        }
        match result {
            Ok(path) => out.push(Effect::Open {
                message_id,
                index,
                path,
            }),
            Err(error) => {
                self.opening.remove(&(message_id, index));
                out.push(attachment_event(
                    message_id,
                    index,
                    AttachmentState::Failed(error),
                ));
            }
        }
    }

    fn attachment_opened(
        &mut self,
        message_id: i64,
        index: usize,
        result: Result<(), String>,
        out: &mut Vec<Effect>,
    ) {
        if self.opening.remove(&(message_id, index)).is_none() {
            return;
        }
        let state = match result {
            Ok(()) => AttachmentState::Opened,
            Err(why) => AttachmentState::Failed(AttachError::Open(why)),
        };
        out.push(attachment_event(message_id, index, state));
    }

    fn load_preview(&mut self, message_id: i64, index: usize, out: &mut Vec<Effect>) {
        if self.previews.config.is_none() {
            return;
        }
        let Some(open) = &self.open else {
            return;
        };
        let Some(message) = open.messages.iter().find(|m| m.id == message_id) else {
            return;
        };
        if message.unsent {
            return;
        }
        let Some(attachment) = message.attachments.get(index) else {
            return;
        };
        let target = PreviewTarget {
            chat_id: open.chat_id,
            message_id: message.id,
            message_guid: &message.guid,
            created_at: message.created_at,
            index,
            attachment,
        };
        self.previews.load_clicked(
            &target,
            self.attachments_dir.as_deref(),
            &self.cache_dir,
            out,
        );
    }

    fn start_direct(&mut self, to: &str, out: &mut Vec<Effect>) {
        if to.chars().any(char::is_control) {
            return;
        }
        let to = to.trim();
        if to.is_empty() {
            return;
        }
        if let Some(chat_id) = self
            .chats
            .iter()
            .find(|chat| !chat.is_group && handles_match(&chat.identifier, to))
            .map(|chat| chat.id)
        {
            self.open_chat(chat_id, out);
            return;
        }
        self.pending_open = None;
        if self.open.is_some() {
            self.stash_open();
            self.shown_conversation = None;
            out.push(Effect::Emit(Event::Conversation(None)));
        }
        self.direct = Some(Direct {
            to: to.to_owned(),
            created_guid: None,
            resolved_chat_id: None,
        });
    }

    fn close_direct(&mut self, out: &mut Vec<Effect>) {
        if self.direct.take().is_some() {
            self.shown_direct = None;
            out.push(Effect::Emit(Event::DirectConversation(None)));
        }
    }

    /// Exits virtual direct mode into the real `chat_id`, transferring any remaining local sends
    /// onto that chat and fetching its metadata if it is not in `self.chats` yet.
    fn transition_direct_to_chat(&mut self, chat_id: i64, now: Now, out: &mut Vec<Effect>) {
        let Some(direct) = self.direct.take() else {
            return;
        };
        let chat = self.chats.iter().find(|chat| chat.id == chat_id).cloned();
        let guid = chat
            .as_ref()
            .map(|c| c.guid.as_str())
            .filter(|g| !g.is_empty())
            .or_else(|| direct.created_guid.as_deref().filter(|g| !g.is_empty()));
        for send in &mut self.sends {
            if send.is_direct_for(&direct.to) {
                send.target = SendTarget::Chat(chat_id);
                if send.chat_guid.is_empty()
                    && let Some(guid) = guid
                {
                    guid.clone_into(&mut send.chat_guid);
                }
            }
        }
        self.shown_direct = None;
        out.push(Effect::Emit(Event::DirectConversation(None)));
        if self.refresh_chat_preview_for_chat(chat_id) {
            self.emit_chats(out);
        }
        if let Some(chat) = chat {
            self.pending_open = None;
            self.open_loaded(&chat, None, out);
        } else if self.chats_get && self.phase == Phase::Connected {
            self.pending_open = Some(PendingOpen {
                chat_id,
                anchor: None,
            });
            self.request_chat_get(chat_id, out);
        } else if self.phase == Phase::Connected {
            self.pending_open = Some(PendingOpen {
                chat_id,
                anchor: None,
            });
            if self.lists_waiting == 0 {
                self.list_chats(now, out);
            }
        }
    }

    /// Transitions out of direct mode when a direct send has succeeded and `self.chats` now holds
    /// the matching 1:1 chat.
    fn try_transition_direct_from_chats(&mut self, out: &mut Vec<Effect>) {
        let Some(direct) = &self.direct else {
            return;
        };
        let has_sent = self
            .sends
            .iter()
            .any(|s| s.is_direct_for(&direct.to) && s.state == SendState::Sent);
        if !has_sent {
            return;
        }
        let created_guid = direct.created_guid.as_deref();
        let Some(chat) = self
            .chats
            .iter()
            .find(|chat| direct_matches_chat(&direct.to, created_guid, chat))
            .cloned()
        else {
            return;
        };
        let Some(direct) = self.direct.take() else {
            return;
        };
        for send in &mut self.sends {
            if send.is_direct_for(&direct.to) {
                send.target = SendTarget::Chat(chat.id);
                if send.chat_guid.is_empty() && !chat.guid.is_empty() {
                    send.chat_guid.clone_from(&chat.guid);
                }
            }
        }
        self.shown_direct = None;
        out.push(Effect::Emit(Event::DirectConversation(None)));
        if self.refresh_chat_preview_for_chat(chat.id) {
            self.emit_chats(out);
        }
        self.pending_open = None;
        self.open_loaded(&chat, None, out);
    }

    fn open_chat(&mut self, chat_id: i64, out: &mut Vec<Effect>) {
        self.close_direct(out);
        self.open_target(chat_id, None, out);
    }

    fn open_chat_at(
        &mut self,
        chat_id: i64,
        message_id: i64,
        at: Timestamp,
        out: &mut Vec<Effect>,
    ) {
        self.close_direct(out);
        if self.open.as_ref().is_some_and(|open| {
            open.chat_id == chat_id && open.messages.iter().any(|m| m.id == message_id)
        }) {
            self.pending_open = None;
            return;
        }
        self.open_target(chat_id, Some((message_id, at)), out);
    }

    fn open_target(
        &mut self,
        chat_id: i64,
        anchor: Option<(i64, Timestamp)>,
        out: &mut Vec<Effect>,
    ) {
        if let Some(chat) = self.chats.iter().find(|chat| chat.id == chat_id).cloned() {
            self.pending_open = None;
            self.open_loaded(&chat, anchor, out);
            return;
        }
        // A chat outside the top-N list (for example from a search hit) can still be opened when
        // imsg supports `chats.get`, which supplies the title and GUID needed to show and send.
        if self.chats_get && self.phase == Phase::Connected {
            self.pending_open = Some(PendingOpen { chat_id, anchor });
            self.request_chat_get(chat_id, out);
        } else {
            self.pending_open = None;
            out.push(Effect::Emit(Event::OpenChatFailed { chat_id }));
        }
    }

    /// Moves the open chat into the in-memory LRU cache if it is a fresh, loaded live-tail view
    /// on a connected link; detached anchor windows, unloaded chats, and stale chats are dropped.
    fn stash_open(&mut self) {
        let Some(old) = self.open.take() else {
            return;
        };
        self.previews.drop_open_chat(old.chat_id);
        if self.phase == Phase::Connected && old.loaded && !old.has_newer && !old.stale {
            self.chat_cache
                .insert(old.chat_id, old.messages, old.has_older);
        }
    }

    fn schedule_initial_previews(&mut self, out: &mut Vec<Effect>) {
        if self.previews.config.is_none() {
            return;
        }
        let Some(open) = &self.open else {
            return;
        };
        let chat_id = open.chat_id;
        for message in open.messages.iter().rev().take(PREFETCH_NEWEST_MESSAGES) {
            self.previews.schedule_message_auto(
                &PreviewMessage {
                    chat_id,
                    id: message.id,
                    guid: &message.guid,
                    created_at: message.created_at,
                    unsent: message.unsent,
                    attachments: &message.attachments,
                },
                self.attachments_dir.as_deref(),
                &self.cache_dir,
                true,
            );
        }
        self.previews.pump(out);
    }

    fn open_loaded(
        &mut self,
        chat: &Chat,
        anchor: Option<(i64, Timestamp)>,
        out: &mut Vec<Effect>,
    ) {
        // Reopening the already-open fresh live-tail chat keeps it in place instead of stashing
        // through the cache (which would trim >200 loaded rows, drop queued previews, or evict).
        if anchor.is_none()
            && self.phase == Phase::Connected
            && let Some(open) = self.open.as_mut()
            && open.chat_id == chat.id
            && open.loaded
            && !open.has_newer
            && !open.stale
        {
            open.guid.clone_from(&chat.guid);
            open.title = chat_title(chat, &self.names);
            open.is_group = chat.is_group;
            self.shown_conversation = None;
            return;
        }
        // Take the target from the cache before stashing the outgoing chat so swapping into a
        // cached chat at full capacity never self-evicts the target or shrinks the cache.
        let cached = if self.phase == Phase::Connected {
            match anchor {
                None => self.chat_cache.take(chat.id),
                Some((message_id, _)) if self.chat_cache.contains_message(chat.id, message_id) => {
                    self.chat_cache.take(chat.id)
                }
                Some(_) => None,
            }
        } else {
            None
        };
        self.stash_open();
        self.opened += 1;
        if let Some(cached) = cached {
            self.open = Some(Open {
                chat_id: chat.id,
                guid: chat.guid.clone(),
                generation: self.opened,
                title: chat_title(chat, &self.names),
                is_group: chat.is_group,
                messages: cached.messages,
                loaded: true,
                stale: false,
                has_older: cached.has_older,
                loading_older: false,
                anchor: None,
                anchor_retrying: false,
                has_newer: false,
                loading_newer: false,
                after_cursor: None,
                newer_probe: None,
            });
            self.shown_conversation = None;
            self.schedule_initial_previews(out);
            return;
        }
        let has_newer = anchor.is_some();
        self.open = Some(Open {
            chat_id: chat.id,
            guid: chat.guid.clone(),
            generation: self.opened,
            title: chat_title(chat, &self.names),
            is_group: chat.is_group,
            messages: Vec::new(),
            loaded: false,
            stale: false,
            has_older: false,
            loading_older: false,
            anchor,
            anchor_retrying: false,
            has_newer,
            loading_newer: false,
            after_cursor: None,
            newer_probe: None,
        });
        self.shown_conversation = None;
        if anchor.is_none()
            && self.phase == Phase::Connected
            && let Some(in_flight) = self.prefetch_in_flight.as_mut()
            && in_flight.chat_id == chat.id
            && in_flight.epoch == self.prefetch_epoch
            && !in_flight.dirty
        {
            in_flight.adopted_open = Some(self.opened);
            return;
        }
        let (kind, end) = match anchor {
            Some((_, at)) => (HistoryKind::Anchor, Some(anchor_end(at))),
            None => (HistoryKind::Initial, None),
        };
        out.push(history_request(chat.id, self.opened, kind, end));
    }

    fn jump_to_latest(&mut self, out: &mut Vec<Effect>) {
        self.pending_open = None;
        let Some(open) = &mut self.open else {
            return;
        };
        if !open.has_newer {
            return;
        }
        let chat_id = open.chat_id;
        self.previews.drop_open_chat(chat_id);
        self.opened += 1;
        let cached = (self.phase == Phase::Connected)
            .then(|| self.chat_cache.take(chat_id))
            .flatten();
        open.generation = self.opened;
        open.stale = false;
        open.loading_older = false;
        open.anchor = None;
        open.anchor_retrying = false;
        open.has_newer = false;
        open.loading_newer = false;
        open.after_cursor = None;
        open.newer_probe = None;
        self.shown_conversation = None;
        if let Some(cached) = cached {
            open.messages = cached.messages;
            open.loaded = true;
            open.has_older = cached.has_older;
            self.schedule_initial_previews(out);
            return;
        }
        open.messages.clear();
        open.loaded = false;
        open.has_older = false;
        out.push(history_request(
            chat_id,
            self.opened,
            HistoryKind::Initial,
            None,
        ));
    }

    fn search_messages(&mut self, query: &str, chat_id: Option<i64>, out: &mut Vec<Effect>) {
        let trimmed = query.trim();
        self.search_seq = self.search_seq.wrapping_add(1);
        self.active_search = None;
        if trimmed.is_empty() {
            out.push(Effect::Emit(Event::SearchResults {
                query: String::new(),
                results: Vec::new(),
                unsupported: false,
                error: None,
            }));
            return;
        }
        if self.phase != Phase::Connected {
            out.push(Effect::Emit(Event::SearchResults {
                query: trimmed.to_owned(),
                results: Vec::new(),
                unsupported: false,
                error: Some("not connected".to_owned()),
            }));
            return;
        }
        if !self.messages_search {
            out.push(Effect::Emit(Event::SearchResults {
                query: trimmed.to_owned(),
                results: Vec::new(),
                unsupported: true,
                error: None,
            }));
            return;
        }
        let mut params = json!({"query": trimmed, "limit": SEARCH_LIMIT});
        if let Some(chat_id) = chat_id {
            params["chat_id"] = chat_id.into();
        }
        let seq = self.search_seq;
        self.active_search = Some((seq, trimmed.to_owned()));
        out.push(request(
            "messages.search",
            Some(params),
            Tag::Search { seq },
        ));
    }

    fn clear_search(&mut self) {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.active_search = None;
    }

    fn search_answered(
        &mut self,
        seq: u64,
        result: Result<Value, RpcError>,
        out: &mut Vec<Effect>,
    ) {
        if self
            .active_search
            .as_ref()
            .is_none_or(|(active, _)| *active != seq)
        {
            return;
        }
        let Some((_, query)) = self.active_search.take() else {
            return;
        };
        let value = match result {
            Ok(value) => value,
            Err(error) if error.code == METHOD_NOT_FOUND => {
                out.push(Effect::Emit(Event::SearchResults {
                    query,
                    results: Vec::new(),
                    unsupported: true,
                    error: None,
                }));
                return;
            }
            Err(error) => {
                out.push(Effect::Emit(Event::SearchResults {
                    query,
                    results: Vec::new(),
                    unsupported: false,
                    error: Some(error.message),
                }));
                return;
            }
        };
        let Some(entries) = value.get("messages").and_then(Value::as_array) else {
            out.push(Effect::Emit(Event::SearchResults {
                query,
                results: Vec::new(),
                unsupported: false,
                error: Some("unexpected search response".to_owned()),
            }));
            return;
        };
        let rows: Vec<Message> = entries
            .iter()
            .filter_map(|entry| Message::deserialize(entry).ok())
            .filter(|row| !row.is_reaction && row.unsent_at.is_none())
            .collect();
        let mut names_changed = false;
        for row in &rows {
            names_changed |= self.learn_name(row);
        }
        let results: Vec<SearchHitView> = rows
            .into_iter()
            .map(|row| {
                let sender = if row.is_from_me {
                    None
                } else {
                    named(row.sender_name.as_deref())
                        .or_else(|| {
                            named(row.sender.as_deref())
                                .and_then(|handle| self.names.get(handle).map(String::as_str))
                        })
                        .or(named(row.sender.as_deref()))
                        .map(str::to_owned)
                };
                let chat_title = self
                    .chats
                    .iter()
                    .find(|chat| chat.id == row.chat_id)
                    .map(|chat| chat_title(chat, &self.names))
                    .or_else(|| sender.clone())
                    .unwrap_or_else(|| format!("Chat #{}", row.chat_id));
                SearchHitView {
                    chat_id: row.chat_id,
                    chat_title,
                    message_id: row.id,
                    sender,
                    from_me: row.is_from_me,
                    text: clean_text(row.text.as_deref()),
                    at: row.created_at,
                }
            })
            .collect();
        if names_changed {
            self.refresh_known_chat_previews();
            self.emit_chats(out);
        }
        out.push(Effect::Emit(Event::SearchResults {
            query,
            results,
            unsupported: false,
            error: None,
        }));
    }

    fn search_not_sent(&mut self, seq: u64, out: &mut Vec<Effect>) {
        if self
            .active_search
            .as_ref()
            .is_none_or(|(active, _)| *active != seq)
        {
            return;
        }
        if let Some((_, query)) = self.active_search.take() {
            out.push(Effect::Emit(Event::SearchResults {
                query,
                results: Vec::new(),
                unsupported: false,
                error: Some("request not sent".to_owned()),
            }));
        }
    }

    fn load_older(&mut self, out: &mut Vec<Effect>) {
        let Some(open) = &mut self.open else {
            return;
        };
        if open.loading_older || !open.has_older {
            return;
        }
        let Some(oldest) = open.messages.first() else {
            return;
        };
        open.loading_older = true;
        out.push(history_request(
            open.chat_id,
            open.generation,
            HistoryKind::Older,
            Some(older_end(oldest.created_at)),
        ));
    }

    fn load_newer(&mut self, now: Now, out: &mut Vec<Effect>) {
        if self.phase != Phase::Connected {
            return;
        }
        let Some(open) = &mut self.open else {
            return;
        };
        if !open.loaded || !open.has_newer || open.loading_newer {
            return;
        }
        let Some((floor_ts, floor_id)) = open.forward_floor() else {
            return;
        };
        open.loading_newer = true;
        if self.messages_after {
            let since_rowid = open.after_cursor.unwrap_or(floor_id);
            out.push(after_request(open.chat_id, open.generation, since_rowid));
            return;
        }
        let window_end = next_expand_window(floor_ts, 0, now.wall);
        open.newer_probe = Some(NewerProbe {
            floor_ts,
            floor_id,
            phase: ProbePhase::Expanding {
                known_empty_up_to: floor_ts,
                step_index: 0,
                window_end,
            },
        });
        out.push(padded_history_range_request(
            open.chat_id,
            open.generation,
            floor_ts,
            window_end,
        ));
    }

    /// Asks for the open chat's newest page again, for what a change since it was loaded could
    /// have altered. A detached historical window stays anchored instead of jumping to the live
    /// tail.
    fn reload_open(&self, out: &mut Vec<Effect>) {
        if let Some(open) = self.open.as_ref().filter(|open| !open.has_newer) {
            out.push(history_request(
                open.chat_id,
                open.generation,
                HistoryKind::Initial,
                None,
            ));
        }
    }

    fn absorb_batch_meta(&mut self, rows: &[Message]) -> bool {
        let mut names_changed = false;
        for row in rows {
            names_changed |= self.learn_name(row);
            self.seeded_rowid = self.seeded_rowid.max(Some(row.id));
            for reaction in &row.reactions {
                self.seeded_rowid = self.seeded_rowid.max(Some(reaction.id));
            }
            if row.unsent_at.is_some() || row.kind == Some(Mutation::Unsent) {
                self.previews.drop_queued_message(row.id);
                // Cancel any in-flight attachment open/fetch so an unsent message's file never
                // opens.
                self.opening.retain(|&(id, _), _| id != row.id);
            }
        }
        self.sends
            .retain(|send| send.id.is_none_or(|id| rows.iter().all(|row| row.id != id)));
        names_changed
    }

    fn history(
        &mut self,
        chat_id: i64,
        kind: HistoryKind,
        generation: u64,
        result: Option<Value>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        // The answer to an opening the window has since left, even if it opened the same chat
        // again: it would fill a view that is still on its first page with the wrong page.
        if self
            .open
            .as_ref()
            .is_none_or(|open| open.chat_id != chat_id || open.generation != generation)
        {
            return;
        }
        let Some((full, rows)) = parse_message_batch(result) else {
            self.history_failed(kind);
            return;
        };
        if kind == HistoryKind::Newer {
            self.newer_history_answered(chat_id, generation, full, rows, now, out);
            return;
        }

        let Some(open) = &self.open else {
            return;
        };
        let retry_anchor = match (kind, open.anchor) {
            (HistoryKind::Anchor, Some((_, at)))
                if full && !rows.is_empty() && rows.iter().all(|row| row.created_at > at) =>
            {
                Some(at)
            }
            _ => None,
        };
        // Keep the open view unloaded and unmerged while AnchorRetry fetches the true anchor
        // window; merging the over-shot burst would emit an un-anchored view and skip any rows in
        // between once forward paging starts.
        if let Some(at) = retry_anchor {
            if let Some(open) = &mut self.open {
                open.anchor_retrying = true;
                open.has_older = false;
                open.loaded = false;
            }
            out.push(history_request(
                chat_id,
                generation,
                HistoryKind::AnchorRetry,
                Some(anchor_retry_end(at)),
            ));
            return;
        }

        let names_changed = self.absorb_batch_meta(&rows);
        let Some(open) = &mut self.open else {
            return;
        };
        let added = open.merge_rows(rows);
        match kind {
            HistoryKind::Initial => {
                if !open.loaded {
                    open.has_older = full;
                }
                open.stale = false;
            }
            HistoryKind::Older => {
                open.loading_older = false;
                open.has_older = full && added > 0;
            }
            HistoryKind::Anchor => {
                open.has_older = full;
            }
            HistoryKind::AnchorRetry => {
                open.has_older = full;
                open.anchor_retrying = false;
            }
            HistoryKind::Newer => unreachable!(),
        }
        open.loaded = true;
        let is_live_open = !open.has_newer;

        if kind == HistoryKind::Initial {
            self.schedule_initial_previews(out);
        }

        let mut previews_changed = if names_changed {
            self.refresh_known_chat_previews()
        } else {
            false
        };
        if is_live_open {
            previews_changed |= self.refresh_chat_preview_for_chat(chat_id);
        }

        // A learned name or newly loaded live tail can update titles or sidebar previews.
        if names_changed || previews_changed {
            self.emit_chats(out);
        }
        if matches!(kind, HistoryKind::Anchor | HistoryKind::AnchorRetry) {
            self.load_newer(now, out);
        }
    }

    fn history_failed(&mut self, kind: HistoryKind) {
        if let Some(open) = &mut self.open {
            match kind {
                HistoryKind::Older => open.loading_older = false,
                HistoryKind::Newer => {
                    open.loading_newer = false;
                    open.newer_probe = None;
                }
                // Keep `loaded = false` (and `anchor_retrying` set) on failed Initial, Anchor, or
                // AnchorRetry so a reconnect re-issues the anchor window instead of treating an
                // empty view as loaded.
                HistoryKind::Initial | HistoryKind::Anchor | HistoryKind::AnchorRetry => {}
            }
        }
    }

    fn after_answered(
        &mut self,
        chat_id: i64,
        generation: u64,
        result: Result<Value, RpcError>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        let Some(open) = &mut self.open else {
            return;
        };
        if open.chat_id != chat_id || open.generation != generation {
            return;
        }
        let value = match result {
            Ok(value) => value,
            Err(error) if matches!(error.code, METHOD_NOT_FOUND | INVALID_PARAMS) => {
                self.messages_after = false;
                open.loading_newer = false;
                open.after_cursor = None;
                open.newer_probe = None;
                self.load_newer(now, out);
                return;
            }
            Err(_) => {
                open.loading_newer = false;
                open.newer_probe = None;
                return;
            }
        };
        let Some(entries) = value.get("messages").and_then(Value::as_array) else {
            self.clear_loading_newer(chat_id, generation);
            return;
        };
        let next_rowid = value.get("next_rowid").and_then(Value::as_i64);
        let has_more = value.get("has_more").and_then(Value::as_bool);
        let rows: Vec<Message> = entries
            .iter()
            .filter_map(|entry| Message::deserialize(entry).ok())
            .collect();
        let max_id_in_batch = rows.iter().map(|row| row.id).max();
        let names_changed = self.absorb_batch_meta(&rows);
        self.seeded_rowid = self.seeded_rowid.max(next_rowid);
        let (reactions, messages): (Vec<_>, Vec<_>) =
            rows.into_iter().partition(|row| row.is_reaction);
        let Some(open) = &mut self.open else {
            return;
        };
        open.merge_rows(messages);
        for reaction in &reactions {
            open.react(reaction);
        }
        open.after_cursor = next_rowid.or(max_id_in_batch).or(open.after_cursor);
        open.loading_newer = false;
        let reached_tail =
            has_more == Some(false) || (has_more.is_none() && entries.len() < HISTORY_LIMIT);
        if reached_tail {
            open.has_newer = false;
            open.stale = true;
            open.after_cursor = None;
            open.newer_probe = None;
            let chat_id = open.chat_id;
            self.chat_cache.take(chat_id);
            self.reload_open(out);
        }
        let mut previews_changed = if names_changed {
            self.refresh_known_chat_previews()
        } else {
            false
        };
        if reached_tail {
            previews_changed |= self.refresh_chat_preview_for_chat(chat_id);
        }
        if names_changed || previews_changed {
            self.emit_chats(out);
        }
    }

    fn newer_history_answered(
        &mut self,
        chat_id: i64,
        generation: u64,
        full: bool,
        rows: Vec<Message>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        let Some(open) = &self.open else {
            return;
        };
        if open.chat_id != chat_id || open.generation != generation {
            return;
        }
        let Some(probe) = open.newer_probe else {
            if let Some(open) = &mut self.open {
                open.loading_newer = false;
            }
            return;
        };
        match probe.phase {
            ProbePhase::Expanding { .. } => self.newer_expanding(probe, full, rows, now, out),
            ProbePhase::Bisecting { .. } => self.newer_bisecting(probe, full, rows, out),
        }
    }

    fn newer_expanding(
        &mut self,
        probe: NewerProbe,
        full: bool,
        rows: Vec<Message>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        let ProbePhase::Expanding {
            known_empty_up_to,
            step_index,
            window_end,
        } = probe.phase
        else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        let added = open.count_new(&rows);
        if !full {
            if window_end.is_none() {
                self.finish_newer_batch(rows, false, out);
            } else if added > 0 {
                self.finish_newer_batch(rows, true, out);
            } else if let Some(next_empty) = window_end {
                advance_expand_step(open, probe, next_empty, step_index + 1, now.wall, out);
            }
            return;
        }
        let Some((connected, min_ts)) = batch_continuity(open, probe, known_empty_up_to, &rows)
        else {
            open.loading_newer = false;
            open.newer_probe = None;
            return;
        };
        if connected {
            if added > 0 {
                self.finish_newer_batch(rows, window_end.is_some(), out);
            } else if let Some(next_empty) = window_end {
                advance_expand_step(open, probe, next_empty, step_index + 1, now.wall, out);
            } else {
                self.finish_newer_batch(Vec::new(), false, out);
            }
            return;
        }
        // Full disconnected page: hold off merging and bisect [known_empty_up_to, min_ts].
        open.newer_probe = Some(NewerProbe {
            phase: ProbePhase::Bisecting {
                low: known_empty_up_to,
                high: min_ts,
                probe_end: min_ts,
                steps: 0,
            },
            ..probe
        });
        out.push(padded_history_range_request(
            open.chat_id,
            open.generation,
            known_empty_up_to,
            Some(min_ts),
        ));
    }

    fn newer_bisecting(
        &mut self,
        probe: NewerProbe,
        full: bool,
        rows: Vec<Message>,
        out: &mut Vec<Effect>,
    ) {
        let ProbePhase::Bisecting {
            low,
            high,
            probe_end,
            steps,
        } = probe.phase
        else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        let added = open.count_new(&rows);
        if !full {
            if added > 0 {
                self.finish_newer_batch(rows, true, out);
            } else {
                advance_bisect_left_empty(open, probe, high, probe_end, steps, out);
            }
            return;
        }
        let Some((connected, min_ts)) = batch_continuity(open, probe, low, &rows) else {
            open.loading_newer = false;
            open.newer_probe = None;
            return;
        };
        if connected {
            if added > 0 {
                self.finish_newer_batch(rows, true, out);
            } else {
                advance_bisect_left_empty(open, probe, high, probe_end, steps, out);
            }
            return;
        }
        let new_high = min_ts.min(probe_end);
        // Require `< 1 ms` (not `<= 1 ms`): `+1 ms` end padding means `probe_end = low + 1 ms`
        // queries up to `low + 2 ms`, so one more midpoint halving is needed to isolate a message at
        // `low` or `low + 1 ms` ahead of an adjacent-millisecond burst.
        if new_high.duration_since(low) < SignedDuration::from_millis(1) {
            self.finish_newer_batch(rows, true, out);
            return;
        }
        let next_steps = steps + 1;
        if next_steps >= MAX_BISECT {
            open.loading_newer = false;
            open.newer_probe = None;
            return;
        }
        let next_probe = midpoint(low, new_high);
        open.newer_probe = Some(NewerProbe {
            phase: ProbePhase::Bisecting {
                low,
                high: new_high,
                probe_end: next_probe,
                steps: next_steps,
            },
            ..probe
        });
        out.push(padded_history_range_request(
            open.chat_id,
            open.generation,
            low,
            Some(next_probe),
        ));
    }

    fn finish_newer_batch(&mut self, rows: Vec<Message>, has_newer: bool, out: &mut Vec<Effect>) {
        let names_changed = self.absorb_batch_meta(&rows);
        let mut reached_tail_chat = None;
        if let Some(open) = &mut self.open {
            open.merge_rows(rows);
            open.loading_newer = false;
            open.newer_probe = None;
            open.has_newer = has_newer;
            if !has_newer {
                open.stale = true;
                reached_tail_chat = Some(open.chat_id);
            }
        }
        if let Some(chat_id) = reached_tail_chat {
            self.chat_cache.take(chat_id);
            self.reload_open(out);
        }
        let mut previews_changed = if names_changed {
            self.refresh_known_chat_previews()
        } else {
            false
        };
        if let Some(chat_id) = reached_tail_chat {
            previews_changed |= self.refresh_chat_preview_for_chat(chat_id);
        }
        if names_changed || previews_changed {
            self.emit_chats(out);
        }
    }

    /// Emits the open conversation when it differs from the one last emitted.
    fn emit_conversation(&mut self, out: &mut Vec<Effect>) {
        let can_send = self.can_send();
        let Some(open) = &mut self.open else {
            return;
        };
        if let Some(chat) = self.chats.iter().find(|chat| chat.id == open.chat_id) {
            open.title = chat_title(chat, &self.names);
            open.is_group = chat.is_group;
        }
        let delivery_target =
            latest_trackable_outgoing(open, &self.sends).and_then(|(id, guid, _)| {
                self.delivery_cache
                    .get(open.chat_id, guid)
                    .map(|status| (id, status))
            });
        let threads = resolve_threads(&open.messages);
        let mut messages: Vec<MessageView> = open
            .messages
            .iter()
            .zip(&threads.reply_roots)
            .map(|(message, reply_root)| {
                let delivery = delivery_target
                    .filter(|(id, _)| *id == message.id)
                    .map(|(_, status)| status);
                message.view(
                    &open.messages,
                    &self.previews.states,
                    delivery,
                    reply_root.as_deref(),
                    &threads.counts,
                )
            })
            .collect();
        if !open.has_newer {
            // An echo that beat its send's answer stands for that send: showing both would draw
            // the message twice. Each echo hides one send, oldest first, as `claim_echoes` pairs
            // them.
            let mut unmatched: Vec<&Echo> = self.echoes.iter().collect();
            messages.extend(
                self.sends
                    .iter()
                    .filter(|send| {
                        if send.state != SendState::Sending {
                            return true;
                        }
                        let echo = unmatched.iter().position(|echo| {
                            send.could_be(echo, &self.chats, self.direct.as_ref())
                        });
                        echo.map(|at| unmatched.remove(at)).is_none()
                    })
                    .filter(|send| send.target == SendTarget::Chat(open.chat_id))
                    .map(Outgoing::view),
            );
            // Stable, so loaded rows keep their order and a send goes after a loaded row of the
            // same instant.
            messages
                .sort_by_key(|message| (message.at, matches!(message.key, MessageKey::Local(_))));
        }
        let view = ConversationView {
            chat_id: open.chat_id,
            title: open.title.clone(),
            is_group: open.is_group,
            messages,
            has_older: open.has_older,
            loading_older: open.loading_older,
            has_newer: open.has_newer,
            loading_newer: open.loading_newer,
            can_send,
        };
        if self.shown_conversation.as_ref() != Some(&view) {
            self.shown_conversation = Some(view.clone());
            out.push(Effect::Emit(Event::Conversation(Some(view))));
        }
    }

    /// Emits the virtual direct conversation when it differs from the one last emitted.
    fn emit_direct(&mut self, out: &mut Vec<Effect>) {
        let can_send = self.can_send();
        let Some(direct) = &self.direct else {
            return;
        };
        let messages: Vec<MessageView> = self
            .sends
            .iter()
            .filter(|send| send.is_direct_for(&direct.to))
            .map(Outgoing::view)
            .collect();
        let view = DirectConversationView {
            to: direct.to.clone(),
            messages,
            can_send,
        };
        if self.shown_direct.as_ref() != Some(&view) {
            self.shown_direct = Some(view.clone());
            out.push(Effect::Emit(Event::DirectConversation(Some(view))));
        }
    }

    fn response(
        &mut self,
        tag: Tag,
        result: Result<Value, RpcError>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        match &result {
            Err(error) => {
                if self.refused(tag, error.code, now, out) {
                    return;
                }
            }
            // The database answered, so it is readable again.
            Ok(_)
                if matches!(
                    tag,
                    Tag::ChatsList { .. } | Tag::History { .. } | Tag::After { .. }
                ) || matches!(
                    tag,
                    Tag::Prefetch { chat_id, epoch }
                        if self
                            .prefetch_in_flight
                            .as_ref()
                            .is_some_and(|f| f.chat_id == chat_id && f.epoch == epoch)
                ) =>
            {
                self.db_tries = 0;
            }
            Ok(_) => {}
        }
        match tag {
            Tag::Status(StatusFor::Startup) => self.startup_status(parse(result), now, out),
            Tag::Status(StatusFor::Contacts) => self.contacts_status(parse(result), now, out),
            Tag::Subscribe => self.subscribed(result.is_ok(), now, out),
            Tag::ChatsList { seq } => self.chats_listed(seq, result.as_ref().ok(), out),
            Tag::History {
                chat_id,
                kind,
                open,
            } => self.history(chat_id, kind, open, result.ok(), now, out),
            Tag::After { chat_id, open } => self.after_answered(chat_id, open, result, now, out),
            Tag::ChatsGet { chat_id, seq } => self.chat_fetched(chat_id, seq, parse(result), out),
            Tag::Send { local } => self.send_answered(local, result, now, out),
            Tag::Search { seq } => self.search_answered(seq, result, out),
            Tag::Prefetch { chat_id, epoch } => {
                self.prefetch_answered(chat_id, epoch, result.ok(), out);
            }
            Tag::SendStatus { chat_id, open, seq } => {
                self.send_status_answered(chat_id, open, seq, parse(result), now);
            }
        }
    }

    /// Acts on an error code that means more than a failed request. True when that is all the
    /// answer needs; false passes it on to the request's own handler.
    fn refused(&mut self, tag: Tag, code: i64, now: Now, out: &mut Vec<Effect>) -> bool {
        match (tag, code) {
            (
                Tag::ChatsList { .. } | Tag::History { .. } | Tag::After { .. },
                DATABASE_UNAVAILABLE,
            ) => {
                // A list stays counted as waiting, so no refresh goes out on top of the retry.
                let wait = self.database_unreadable(out);
                self.db_retries.push((now.mono + wait, tag));
                true
            }
            // Without the feed the link is no use, so the handler restarts it as for any failure.
            (Tag::Subscribe, DATABASE_UNAVAILABLE) => {
                self.database_unreadable(out);
                false
            }
            (Tag::Status(StatusFor::Startup), _) if self.phase == Phase::Checking => {
                self.startup_refused("status", code, now, out)
            }
            // Only at startup: after an overflow, what imsg refused may be the cursor the overflow
            // named, and the startup that follows subscribes from the state's own.
            (Tag::Subscribe, _) if self.phase == Phase::Subscribing => {
                self.startup_refused("watch.subscribe", code, now, out)
            }
            (Tag::Prefetch { chat_id, epoch }, DATABASE_UNAVAILABLE) => {
                if let Some(in_flight) = self
                    .prefetch_in_flight
                    .as_ref()
                    .filter(|f| f.chat_id == chat_id && f.epoch == epoch)
                    && let Some(generation) = in_flight.adopted_open
                    && self.open.as_ref().is_some_and(|o| {
                        o.chat_id == chat_id
                            && o.generation == generation
                            && !o.loaded
                            && !o.has_newer
                    })
                {
                    self.prefetch_in_flight = None;
                    let wait = self.database_unreadable(out);
                    self.db_retries.push((
                        now.mono + wait,
                        Tag::History {
                            chat_id,
                            kind: HistoryKind::Initial,
                            open: generation,
                        },
                    ));
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Stops the link for good when imsg does not know a startup request's method or refuses its
    /// params; whether it did.
    fn startup_refused(
        &mut self,
        method: &str,
        code: i64,
        now: Now,
        out: &mut Vec<Effect>,
    ) -> bool {
        let reason = match code {
            METHOD_NOT_FOUND => FailReason::MissingMethod(method.to_owned()),
            INVALID_PARAMS => FailReason::Incompatible {
                method: method.to_owned(),
            },
            _ => return false,
        };
        self.fail(reason, now, out);
        out.push(Effect::StopLink);
        true
    }

    /// Counts an answer that found the database unreadable, telling the window on the first in a
    /// row; returns how long a request it refused waits before it is asked again.
    fn database_unreadable(&mut self, out: &mut Vec<Effect>) -> Duration {
        if self.db_tries == 0 {
            out.push(Effect::Emit(Event::Notice(Notice::DatabaseUnavailable)));
        }
        self.db_tries = self.db_tries.saturating_add(1);
        self.backoff(self.db_tries)
    }

    /// Asks again each request whose wait for the database is over.
    fn retry_database(&mut self, now: Now, out: &mut Vec<Effect>) {
        let (due, waiting) = std::mem::take(&mut self.db_retries)
            .into_iter()
            .partition(|(at, _)| now.mono >= *at);
        self.db_retries = waiting;
        for (_, tag) in due {
            match tag {
                Tag::ChatsList { seq } => {
                    if seq < self.chats_list_seq {
                        // A newer list request superseded this retry; drop the stale count.
                        self.lists_waiting = self.lists_waiting.saturating_sub(1);
                        self.finish_contacts_refresh(out);
                    } else {
                        self.ask_for_list(seq, now, out);
                    }
                }
                Tag::History {
                    chat_id,
                    kind,
                    open,
                } => self.ask_history_again(chat_id, kind, open, out),
                Tag::After { chat_id, open } => self.ask_after_again(chat_id, open, out),
                Tag::Status(StatusFor::Startup) => {
                    out.push(request("status", None, Tag::Status(StatusFor::Startup)));
                }
                // Nothing keeps any other request.
                _ => {}
            }
        }
    }

    /// Asks again for a page that found the database unreadable, unless the window has since left
    /// the opening that asked.
    fn ask_history_again(
        &self,
        chat_id: i64,
        kind: HistoryKind,
        generation: u64,
        out: &mut Vec<Effect>,
    ) {
        let Some(open) = self
            .open
            .as_ref()
            .filter(|open| open.chat_id == chat_id && open.generation == generation)
        else {
            return;
        };
        if kind == HistoryKind::Newer {
            let Some(probe) = open.newer_probe else {
                return;
            };
            let (start, end) = match probe.phase {
                ProbePhase::Expanding {
                    known_empty_up_to,
                    window_end,
                    ..
                } => (known_empty_up_to, window_end),
                ProbePhase::Bisecting { low, probe_end, .. } => (low, Some(probe_end)),
            };
            out.push(padded_history_range_request(
                chat_id, generation, start, end,
            ));
            return;
        }
        let end = match kind {
            HistoryKind::Initial => None,
            HistoryKind::Older => {
                // `LoadOlder` asks only once a message is loaded, and loaded messages stay.
                let Some(oldest) = open.messages.first() else {
                    return;
                };
                Some(older_end(oldest.created_at))
            }
            HistoryKind::Anchor => {
                let Some((_, at)) = open.anchor else {
                    return;
                };
                Some(anchor_end(at))
            }
            HistoryKind::AnchorRetry => {
                let Some((_, at)) = open.anchor else {
                    return;
                };
                Some(anchor_retry_end(at))
            }
            HistoryKind::Newer => unreachable!(),
        };
        out.push(history_request(chat_id, generation, kind, end));
    }

    fn ask_after_again(&self, chat_id: i64, generation: u64, out: &mut Vec<Effect>) {
        let Some(open) = self
            .open
            .as_ref()
            .filter(|open| open.chat_id == chat_id && open.generation == generation)
        else {
            return;
        };
        let Some(since_rowid) = open
            .after_cursor
            .or_else(|| open.forward_floor().map(|(_, id)| id))
        else {
            return;
        };
        out.push(after_request(chat_id, generation, since_rowid));
    }

    fn clear_loading_newer(&mut self, chat_id: i64, generation: u64) {
        if let Some(open) = self
            .open
            .as_mut()
            .filter(|open| open.chat_id == chat_id && open.generation == generation)
        {
            open.loading_newer = false;
            open.newer_probe = None;
        }
    }

    /// A request the runner could not hand to a link: no answer will come, so what waits on it
    /// lets go as it would for an error answer.
    fn not_sent(&mut self, tag: Tag, now: Now, out: &mut Vec<Effect>) {
        match tag {
            Tag::Status(StatusFor::Startup) => self.startup_status(None, now, out),
            Tag::Status(StatusFor::Contacts) => self.contacts_status(None, now, out),
            Tag::Subscribe => self.subscribed(false, now, out),
            Tag::ChatsList { seq } => self.chats_listed(seq, None, out),
            Tag::History {
                chat_id,
                kind,
                open,
            } => self.history(chat_id, kind, open, None, now, out),
            Tag::After { chat_id, open } => self.clear_loading_newer(chat_id, open),
            Tag::ChatsGet { chat_id, seq } => self.chat_fetched(chat_id, seq, None, out),
            Tag::Send { local } => self.send_not_taken(local, now, out),
            Tag::Search { seq } => self.search_not_sent(seq, out),
            Tag::Prefetch { chat_id, epoch } => self.prefetch_answered(chat_id, epoch, None, out),
            Tag::SendStatus { chat_id, open, seq } => {
                self.send_status_answered(chat_id, open, seq, None, now);
            }
        }
    }

    fn startup_status(&mut self, status: Option<Status>, now: Now, out: &mut Vec<Effect>) {
        if self.phase != Phase::Checking {
            return;
        }
        let Some(status) = status else {
            // Without a status the methods cannot be checked; a new link may answer.
            self.restart(now, out);
            return;
        };
        if !status.database.ready {
            // imsg lists its database reads only while it can read the database, so the methods
            // say nothing until then. The same imsg reports it ready once it can, so the status is
            // asked again on this link.
            let wait = self.database_unreadable(out);
            self.db_retries
                .push((now.mono + wait, Tag::Status(StatusFor::Startup)));
            return;
        }
        if let Some(missing) = REQUIRED_METHODS
            .into_iter()
            .find(|required| !status.methods.iter().any(|m| m == required))
        {
            // An imsg without the method will not grow one on a retry.
            self.fail(FailReason::MissingMethod(missing.to_owned()), now, out);
            out.push(Effect::StopLink);
            return;
        }
        self.chats_get = status.methods.iter().any(|m| m == "chats.get");
        self.messages_search = status.methods.iter().any(|m| m == "messages.search");
        self.messages_after = status.methods.iter().any(|m| m == "messages.after");
        self.has_send_status = status.methods.iter().any(|m| m == "message.send_status");
        self.attachments_dir = status.database.path.as_deref().and_then(messages_dir);
        self.phase = Phase::Subscribing;
        out.push(request(
            "watch.subscribe",
            Some(self.subscribe_params()),
            Tag::Subscribe,
        ));
        self.list_chats(now, out);
        self.contacts = if status.contacts.available {
            Contacts::Ready
        } else if self.contacts == Contacts::GaveUp {
            Contacts::GaveUp
        } else {
            Contacts::Polling {
                next: now.mono + self.timing.contacts_poll,
                give_up: now.mono + self.timing.contacts_give_up,
                waiting: false,
            }
        };
        self.emit_contacts_loading(out);
    }

    fn contacts_status(&mut self, status: Option<Status>, now: Now, out: &mut Vec<Effect>) {
        match &mut self.contacts {
            Contacts::Polling { waiting, .. } => *waiting = false,
            // A poll still out when the session gave up can yet bring the names.
            Contacts::GaveUp => {}
            Contacts::Unknown | Contacts::Ready => return,
        }
        if status.is_some_and(|status| status.contacts.available) {
            self.contacts = Contacts::Ready;
            // Keep `ContactsLoading(true)` active until the refreshed list arrives so known-only
            // views do not briefly flash empty while `chats.list` is in flight.
            if self.shown_contacts_loading {
                self.contacts_refresh_pending = true;
            }
            let previews_changed = self.refresh_known_chat_previews();
            // The list fetched before names loaded titles chats by handle, and the open chat's
            // messages carry handles where names now exist.
            self.invalidate_cache();
            if let Some(open) = &mut self.open {
                open.stale = true;
            }
            if previews_changed {
                self.emit_chats(out);
            }
            self.list_chats(now, out);
            self.reload_open(out);
        }
    }

    fn subscribed(&mut self, ok: bool, now: Now, out: &mut Vec<Effect>) {
        // A subscription asked for after an overflow answers while connected: if it fails, the
        // feed is gone and a new link has to subscribe again.
        if self.phase == Phase::Connected && !ok {
            self.restart(now, out);
            return;
        }
        if self.phase != Phase::Subscribing {
            return;
        }
        if ok {
            self.phase = Phase::Connected;
            self.connected_at = Some(now.mono);
            // A window may drop the database notice when the link connects, and imsg can refuse
            // the startup list before it answers the subscription: the streak starts afresh here
            // so that the next refusal tells the window again.
            self.db_tries = 0;
            out.push(Effect::Emit(Event::Link(LinkState::Connected)));
            if let Some(chat_id) = self.direct.as_ref().and_then(|d| d.resolved_chat_id) {
                self.transition_direct_to_chat(chat_id, now, out);
            }
            self.flush_deferred_cleanups(out);
            if self.relinked {
                self.reload_open(out);
                if let Some(open) = self.open.as_ref().filter(|o| o.has_newer && !o.loaded)
                    && let Some((_, at)) = open.anchor
                {
                    let (kind, end) = if open.anchor_retrying {
                        (HistoryKind::AnchorRetry, anchor_retry_end(at))
                    } else {
                        (HistoryKind::Anchor, anchor_end(at))
                    };
                    out.push(history_request(
                        open.chat_id,
                        open.generation,
                        kind,
                        Some(end),
                    ));
                }
            }
        } else {
            // Without the watch feed no new message would arrive; a new link subscribes again.
            self.restart(now, out);
        }
    }

    fn chats_listed(&mut self, seq: u64, result: Option<&Value>, out: &mut Vec<Effect>) {
        self.lists_waiting = self.lists_waiting.saturating_sub(1);
        // Drop responses older than a list already applied so out-of-order replies cannot revert
        // contact names or newer chat ordering.
        if seq <= self.applied_chats_list_seq {
            self.finish_contacts_refresh(out);
            return;
        }
        // Without `chats.get` the list is what answers for a chat named by a new row; one that
        // is still missing, or a list that failed, must not leave the chat unasked for.
        if !self.chats_get {
            self.held.clear();
        }
        // A failed list leaves the last one shown; the next refresh asks again.
        let Some(entries) = result
            .and_then(|result| result.get("chats"))
            .and_then(Value::as_array)
        else {
            self.finish_contacts_refresh(out);
            return;
        };
        self.applied_chats_list_seq = seq;
        self.prefetch_failed.clear();
        // Chat by chat, so one that does not parse cannot hide the rest.
        let chats: Vec<Chat> = entries
            .iter()
            .filter_map(|entry| Chat::deserialize(entry).ok())
            .collect();
        for chat in &chats {
            self.learn_chat_name(chat);
        }
        self.chats = chats;
        self.sort_chats();
        self.prune_chat_previews();
        self.refresh_known_chat_previews();
        self.emit_chats(out);
        if let Some(pending) = self.pending_open
            && let Some(chat) = self
                .chats
                .iter()
                .find(|chat| chat.id == pending.chat_id)
                .cloned()
        {
            self.pending_open = None;
            self.open_loaded(&chat, pending.anchor, out);
        }
        self.try_transition_direct_from_chats(out);
        self.finish_contacts_refresh(out);
    }

    /// Clears `contacts_refresh_pending` once all in-flight `chats.list` calls settle, emitting
    /// `ContactsLoading(false)` after the refreshed chats have been delivered.
    fn finish_contacts_refresh(&mut self, out: &mut Vec<Effect>) {
        if self.contacts_refresh_pending && self.lists_waiting == 0 {
            self.contacts_refresh_pending = false;
            self.emit_contacts_loading(out);
        }
    }

    /// Records a 1:1 chat's contact name under its handle; whether it changed what was known.
    fn learn_chat_name(&mut self, chat: &Chat) -> bool {
        if chat.is_group {
            return false;
        }
        let Some(name) = named(chat.contact_name.as_deref()) else {
            return false;
        };
        if chat.identifier.trim().is_empty() {
            return false;
        }
        self.names
            .insert(chat.identifier.clone(), name.to_owned())
            .as_deref()
            != Some(name)
    }

    /// Emits `Event::ContactsLoading` only when the contacts warm-up state changes.
    fn emit_contacts_loading(&mut self, out: &mut Vec<Effect>) {
        let loading =
            matches!(self.contacts, Contacts::Polling { .. }) || self.contacts_refresh_pending;
        if self.shown_contacts_loading != loading {
            self.shown_contacts_loading = loading;
            out.push(Effect::Emit(Event::ContactsLoading(loading)));
        }
    }

    /// Newest first. Stable, so chats with the same time keep their order from one pass to the
    /// next.
    fn sort_chats(&mut self) {
        self.chats.sort_by_key(|chat| Reverse(chat.last_message_at));
    }

    /// Records a sender's name from a row; whether it changed what was known.
    fn learn_name(&mut self, row: &Message) -> bool {
        let (Some(sender), Some(name)) = (&row.sender, named(row.sender_name.as_deref())) else {
            return false;
        };
        self.names
            .insert(sender.clone(), name.to_owned())
            .as_deref()
            != Some(name)
    }

    fn notification(&mut self, notification: Notification, now: Now, out: &mut Vec<Effect>) {
        match notification {
            Notification::Message(row) => self.live_row(row, now, out),
            Notification::Overflow { resume_after_rowid } => {
                self.overflowed(resume_after_rowid, out);
            }
            Notification::Other(_) => {}
        }
    }

    /// The feed ended because its buffer filled, so rows may have been missed: subscribe again
    /// from where it stopped and load the open chat's newest page afresh.
    fn overflowed(&mut self, resume_after: Option<i64>, out: &mut Vec<Effect>) {
        if self.phase != Phase::Connected {
            return;
        }
        let mut params = self.subscribe_params();
        if let Some(rowid) = resume_after {
            params["since_rowid"] = rowid.into();
        }
        out.push(request("watch.subscribe", Some(params), Tag::Subscribe));
        self.invalidate_cache();
        if let Some(open) = &mut self.open {
            open.stale = true;
        }
        self.reload_open(out);
    }

    fn live_row(&mut self, row: Message, now: Now, out: &mut Vec<Effect>) {
        let mut chats_changed = self.learn_name(&row);
        if chats_changed {
            self.refresh_known_chat_previews();
        }
        if row.kind.is_some() {
            chats_changed |= self.mutate(row);
        } else {
            chats_changed |= self.add_row(row, now, out);
        }
        if chats_changed {
            self.emit_chats(out);
        }
    }

    /// An edit or unsend replaces the loaded row. It is not a new row, so it moves neither the
    /// cursor nor the chat's time.
    fn mutate(&mut self, row: Message) -> bool {
        if row.unsent_at.is_some() || row.kind == Some(Mutation::Unsent) {
            self.previews.drop_queued_message(row.id);
            // Cancel any in-flight attachment open/fetch so an unsent message's file never opens.
            self.opening.retain(|&(id, _), _| id != row.id);
        }
        let chat_id = row.chat_id;
        if let Some(in_flight) = self.prefetch_in_flight.as_mut()
            && in_flight.chat_id == chat_id
        {
            in_flight.dirty = true;
        }
        let is_reaction = row.is_reaction;
        let row_id = row.id;
        let has_cached = self.chat_cache.get_mut(chat_id).is_some();
        let is_live_open = self.open.as_ref().is_some_and(|open| {
            open.chat_id == chat_id && !open.has_newer && (open.loaded || !open.messages.is_empty())
        });
        if let Some(open) = self.open.as_mut().filter(|open| open.chat_id == chat_id) {
            if has_cached {
                apply_mutation(&mut open.messages, row.clone());
            } else if is_live_open {
                apply_mutation(&mut open.messages, row);
                return !is_reaction && self.refresh_chat_preview_for_chat(chat_id);
            } else {
                // Detached anchor view without a cached live tail: still let an edit to the
                // tracked latest message update `chat_previews` below.
                apply_mutation(&mut open.messages, row.clone());
            }
        }
        if let Some(cached) = self.chat_cache.get_mut(chat_id) {
            apply_mutation(&mut cached.messages, row);
            return !is_reaction && self.refresh_chat_preview_for_chat(chat_id);
        }
        if is_reaction {
            return false;
        }
        let Some(is_group) = self.chat_is_group(chat_id) else {
            return false;
        };
        if self
            .chat_previews
            .get(&chat_id)
            .and_then(|preview| preview.message_id)
            == Some(row_id)
        {
            let loaded = Loaded::new(row);
            let text = format_chat_preview(&loaded, is_group, &self.names);
            return set_chat_preview(&mut self.chat_previews, chat_id, Some(row_id), text);
        }
        false
    }

    /// A new row: the open chat shows it, and its chat's time and unread count follow. Whether
    /// the chat list changed.
    fn add_row(&mut self, row: Message, now: Now, out: &mut Vec<Effect>) -> bool {
        // The feed delivers rows in id order, so one at or below the newest seen is a repeat.
        let fresh = self.watch_rowid < Some(row.id);
        self.watch_rowid = self.watch_rowid.max(Some(row.id));
        let direct_chat = if row.is_reaction {
            None
        } else {
            self.row_for_sends(&row, fresh)
        };
        let chat_id = row.chat_id;
        if let Some(in_flight) = self.prefetch_in_flight.as_mut()
            && in_flight.chat_id == chat_id
        {
            in_flight.dirty = true;
        }
        let created_at = row.created_at;
        let is_reaction = row.is_reaction;
        let unread = !row.is_from_me && row.is_read != Some(true);
        let is_live_open = self
            .open
            .as_ref()
            .is_some_and(|open| open.chat_id == chat_id && !open.has_newer);
        let mut uncached_row: Option<Message> = None;
        if is_reaction {
            if let Some(open) = self.open.as_mut().filter(|open| open.chat_id == chat_id) {
                open.react(&row);
            }
            if let Some(cached) = self.chat_cache.get_mut(chat_id) {
                apply_reaction(&mut cached.messages, &row);
            }
        } else {
            let already_in_open = self.open.as_ref().is_some_and(|open| {
                open.chat_id == chat_id && open.messages.iter().any(|m| m.id == row.id)
            });
            let already_in_cache = self.chat_cache.contains_message(chat_id, row.id);
            if !already_in_open && !already_in_cache && self.previews.config.is_some() {
                self.previews.schedule_message_auto(
                    &PreviewMessage {
                        chat_id,
                        id: row.id,
                        guid: &row.guid,
                        created_at,
                        unsent: row.unsent_at.is_some() || row.kind == Some(Mutation::Unsent),
                        attachments: &row.attachments,
                    },
                    self.attachments_dir.as_deref(),
                    &self.cache_dir,
                    false,
                );
                self.previews.pump(out);
            }
            if !already_in_open
                && let Some(open) = self
                    .open
                    .as_mut()
                    .filter(|open| open.chat_id == chat_id && !open.has_newer)
            {
                open.messages.push(Loaded::new(row));
                open.messages.sort_by_key(|m| (m.created_at, m.id));
            } else if !already_in_cache && let Some(cached) = self.chat_cache.get_mut(chat_id) {
                cached.push_live(row);
            } else if !already_in_open && !already_in_cache {
                uncached_row = Some(row);
            }
        }
        let count_unread = fresh && unread && !is_live_open;
        let Some(chat) = self.chats.iter_mut().find(|chat| chat.id == chat_id) else {
            self.hold(chat_id, created_at, count_unread, uncached_row, now, out);
            if let Some(target_chat) = direct_chat {
                self.transition_direct_to_chat(target_chat, now, out);
            }
            return false;
        };
        // Forward only: a row delivered late must not move its chat down. Updating even when
        // `already_in_open` covers history beating watch to the same row.
        let prev_time = chat.last_message_at;
        chat.last_message_at = chat.last_message_at.max(Some(created_at));
        let is_group = chat.is_group;
        let mut changed = chat.last_message_at != prev_time;
        if count_unread {
            chat.unread_count = Some(chat.unread_count.unwrap_or(0) + 1);
            changed = true;
        }
        if changed {
            self.sort_chats();
        }
        if !is_reaction {
            if stored_live_messages(self.open.as_ref(), &self.chat_cache, chat_id).is_some() {
                changed |= self.refresh_chat_preview_for_chat(chat_id);
            } else if let Some(row) = uncached_row {
                changed |= self.update_uncached_preview_on_arrival(chat_id, is_group, row);
            }
        }
        if let Some(target_chat) = direct_chat {
            self.transition_direct_to_chat(target_chat, now, out);
        }
        changed
    }

    /// Notes a row of a chat the list does not hold, and asks for the chat once.
    fn hold(
        &mut self,
        chat_id: i64,
        created_at: Timestamp,
        unread: bool,
        newest_message: Option<Message>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        let first = !self.held.contains_key(&chat_id);
        let held = self.held.entry(chat_id).or_default();
        held.newest = held.newest.max(Some(created_at));
        held.unread += u32::from(unread);
        if let Some(row) = newest_message
            && held
                .newest_message
                .as_ref()
                .is_none_or(|prev| (row.created_at, row.id) >= (prev.created_at, prev.id))
        {
            held.newest_message = Some(row);
        }
        if self.chats_get {
            self.request_chat_get(chat_id, out);
        } else if first && self.lists_waiting == 0 {
            self.list_chats(now, out);
        }
    }

    /// Sends at most one in-flight `chats.get` per `chat_id`, numbered so stale answers are
    /// ignored.
    fn request_chat_get(&mut self, chat_id: i64, out: &mut Vec<Effect>) {
        if self.chats_getting.contains_key(&chat_id) {
            return;
        }
        self.chats_get_seq = self.chats_get_seq.wrapping_add(1);
        let seq = self.chats_get_seq;
        self.chats_getting.insert(chat_id, seq);
        out.push(request(
            "chats.get",
            Some(json!({"chat_id": chat_id})),
            Tag::ChatsGet { chat_id, seq },
        ));
    }

    /// The answer to `chats.get`. `chats.get` carries no time or unread count, so the rows held
    /// while it was out supply them; when requested by `open_chat`, opens the chat directly.
    fn chat_fetched(&mut self, chat_id: i64, seq: u64, chat: Option<Chat>, out: &mut Vec<Effect>) {
        if self.chats_getting.get(&chat_id) != Some(&seq) {
            return;
        }
        self.chats_getting.remove(&chat_id);
        let held = self.held.remove(&chat_id);
        let opening = self
            .pending_open
            .filter(|pending| pending.chat_id == chat_id);
        if opening.is_some() {
            self.pending_open = None;
        }
        let Some(mut chat) = chat else {
            if opening.is_some() {
                out.push(Effect::Emit(Event::OpenChatFailed { chat_id }));
            }
            return;
        };
        if chat.id != chat_id {
            if opening.is_some() {
                out.push(Effect::Emit(Event::OpenChatFailed { chat_id }));
            }
            return;
        }
        if held.is_none() && opening.is_none() {
            return;
        }
        let name_changed = self.learn_chat_name(&chat);
        if let Some(held) = held {
            // A list that arrived first already holds the chat.
            if self.chats.iter().any(|known| known.id == chat_id) {
                let mut changed = name_changed;
                if name_changed {
                    changed |= self.refresh_known_chat_previews();
                }
                if let Some(row) = held.newest_message
                    && stored_live_messages(self.open.as_ref(), &self.chat_cache, chat_id).is_none()
                {
                    changed |= self.update_uncached_preview_on_arrival(chat_id, chat.is_group, row);
                }
                if changed {
                    self.emit_chats(out);
                }
            } else {
                chat.last_message_at = held.newest;
                chat.unread_count = Some(held.unread);
                self.chats.push(chat.clone());
                self.sort_chats();
                if let Some(row) = held.newest_message {
                    self.update_uncached_preview_on_arrival(chat_id, chat.is_group, row);
                }
                if name_changed {
                    self.refresh_known_chat_previews();
                }
                self.emit_chats(out);
            }
        } else if name_changed {
            self.refresh_known_chat_previews();
            self.emit_chats(out);
        }
        if let Some(pending) = opening {
            self.open_loaded(&chat, pending.anchor, out);
        }
    }

    /// Emits the chat list when it differs from the one last emitted.
    fn emit_chats(&mut self, out: &mut Vec<Effect>) {
        let views: Vec<ChatView> = self
            .chats
            .iter()
            .map(|chat| chat_view(chat, &self.names, &self.seen, &self.chat_previews))
            .collect();
        if self.shown.as_ref() != Some(&views) {
            self.shown = Some(views.clone());
            out.push(Effect::Emit(Event::Chats(views)));
        }
    }

    fn chat_is_group(&self, chat_id: i64) -> Option<bool> {
        self.chats
            .iter()
            .find(|chat| chat.id == chat_id)
            .map(|chat| chat.is_group)
    }

    fn refresh_chat_preview_for_chat(&mut self, chat_id: i64) -> bool {
        let Some(is_group) = self.chat_is_group(chat_id) else {
            return false;
        };
        if let Some(stored) = stored_live_messages(self.open.as_ref(), &self.chat_cache, chat_id) {
            return refresh_chat_preview_from_messages(
                &mut self.chat_previews,
                &self.names,
                chat_id,
                is_group,
                stored,
                &self.sends,
            );
        }
        let newest_send = self.sends.iter().rev().find(|send| {
            send.target == SendTarget::Chat(chat_id)
                && matches!(
                    send.state,
                    SendState::Uploading | SendState::Sending | SendState::Sent
                )
        });
        if let Some(send) = newest_send {
            let text = format_outgoing_preview(send);
            return set_chat_preview(&mut self.chat_previews, chat_id, None, text);
        }
        if self
            .chat_previews
            .get(&chat_id)
            .is_some_and(|preview| preview.message_id.is_none())
        {
            return self.chat_previews.remove(&chat_id).is_some();
        }
        false
    }

    fn refresh_known_chat_previews(&mut self) -> bool {
        let mut changed = false;
        let mut ids: Vec<i64> = self
            .chat_cache
            .entries
            .iter()
            .map(|cached| cached.chat_id)
            .collect();
        if let Some(open) = self
            .open
            .as_ref()
            .filter(|open| !open.has_newer && (open.loaded || !open.messages.is_empty()))
            && !ids.contains(&open.chat_id)
        {
            ids.push(open.chat_id);
        }
        for chat_id in ids {
            changed |= self.refresh_chat_preview_for_chat(chat_id);
        }
        changed
    }

    fn update_uncached_preview_on_arrival(
        &mut self,
        chat_id: i64,
        is_group: bool,
        row: Message,
    ) -> bool {
        // Keep an active local send ahead of older replayed rows on uncached chats.
        let blocked_by_send = self.sends.iter().rev().any(|send| {
            send.target == SendTarget::Chat(chat_id)
                && matches!(
                    send.state,
                    SendState::Uploading | SendState::Sending | SendState::Sent
                )
                && send.after.is_some_and(|after| row.id <= after)
        });
        if blocked_by_send {
            return false;
        }
        let tracked = self
            .chat_previews
            .get(&chat_id)
            .and_then(|preview| preview.message_id);
        if tracked.is_some_and(|prev_id| row.id < prev_id) {
            return false;
        }
        let loaded = Loaded::new(row);
        let text = format_chat_preview(&loaded, is_group, &self.names);
        set_chat_preview(&mut self.chat_previews, chat_id, Some(loaded.id), text)
    }

    fn prune_chat_previews(&mut self) {
        self.chat_previews
            .retain(|chat_id, _| self.chats.iter().any(|chat| chat.id == *chat_id));
    }

    fn tick(&mut self, now: Now, out: &mut Vec<Effect>) {
        match self.phase {
            Phase::Retrying { at } if now.mono >= at => {
                self.phase = Phase::Starting;
                out.push(Effect::StartLink);
            }
            // One list at a time: a refresh on top of an unanswered one would only stack up.
            Phase::Connected
                if self.lists_waiting == 0
                    && self.next_refresh.is_some_and(|at| now.mono >= at) =>
            {
                self.list_chats(now, out);
            }
            _ => {}
        }
        self.retry_database(now, out);
        if let Contacts::Polling {
            next,
            give_up,
            waiting,
        } = &mut self.contacts
        {
            if now.mono >= *give_up {
                self.contacts = Contacts::GaveUp;
                self.emit_contacts_loading(out);
                out.push(Effect::Emit(Event::Notice(Notice::ContactsUnavailable)));
            } else if !*waiting && now.mono >= *next {
                *waiting = true;
                *next = now.mono + self.timing.contacts_poll;
                out.push(request("status", None, Tag::Status(StatusFor::Contacts)));
            }
        }
    }

    /// Asks for the chat list and moves the next refresh a full period on.
    fn list_chats(&mut self, now: Now, out: &mut Vec<Effect>) {
        self.chats_list_seq = self.chats_list_seq.wrapping_add(1);
        let seq = self.chats_list_seq;
        self.lists_waiting += 1;
        self.ask_for_list(seq, now, out);
    }

    /// `list_chats` for a list already counted as waiting.
    fn ask_for_list(&mut self, seq: u64, now: Now, out: &mut Vec<Effect>) {
        self.next_refresh = Some(now.mono + self.timing.chats_refresh);
        out.push(request(
            "chats.list",
            Some(json!({"limit": CHATS_LIMIT})),
            Tag::ChatsList { seq },
        ));
    }

    fn subscribe_params(&self) -> Value {
        let mut params = json!({"attachments": true, "include_reactions": true});
        // Prefer the global watch cursor once watch has delivered a row so out-of-band per-chat
        // history reads cannot skip undelivered watch rows in other chats; fall back to the
        // history-seeded rowid before the first watch row arrives.
        if let Some(rowid) = self.watch_rowid.or(self.seeded_rowid) {
            params["since_rowid"] = rowid.into();
        }
        params
    }

    /// Stops a link that answered the startup wrongly, then starts again as if it had dropped.
    fn restart(&mut self, now: Now, out: &mut Vec<Effect>) {
        out.push(Effect::StopLink);
        self.retry_later(now, out);
    }

    /// Starts a new link once the next try's wait is over.
    fn retry_later(&mut self, now: Now, out: &mut Vec<Effect>) {
        let previews_changed = self.link_gone(now, out);
        self.tries = self.tries.saturating_add(1);
        let wait = self.backoff(self.tries);
        self.phase = Phase::Retrying {
            at: now.mono + wait,
        };
        out.push(Effect::Emit(Event::Link(LinkState::Reconnecting {
            attempt: self.tries,
            retry_in: wait,
        })));
        if previews_changed {
            self.emit_chats(out);
        }
    }

    /// The wait before try `n`: `backoff_start`, doubled for each try before it, at most
    /// `backoff_max`.
    fn backoff(&self, n: u32) -> Duration {
        // Capped so the shift cannot overflow; the cap on the wait comes long before.
        let doublings = n.saturating_sub(1).min(31);
        self.timing
            .backoff_start
            .saturating_mul(1 << doublings)
            .min(self.timing.backoff_max)
    }

    fn fail(&mut self, reason: FailReason, now: Now, out: &mut Vec<Effect>) {
        let previews_changed = self.link_gone(now, out);
        self.phase = Phase::Failed;
        out.push(Effect::Emit(Event::Link(LinkState::Failed { reason })));
        if previews_changed {
            self.emit_chats(out);
        }
    }

    /// Drops what waited on the link: none of its answers can arrive any more, and a poll or
    /// refresh left due would go to the next link before its startup checks. An older page still
    /// loading would otherwise block `LoadOlder` until the chat is opened again.
    #[must_use]
    fn link_gone(&mut self, now: Now, out: &mut Vec<Effect>) -> bool {
        // A link that stayed up long enough shows the Mac reachable again, so the next try waits
        // the least; one that keeps dropping soon after it connects keeps the waits growing.
        if self.connected_at.take().is_some_and(|at| {
            now.mono.saturating_duration_since(at) >= self.timing.backoff_reset_after
        }) {
            self.tries = 0;
        }
        self.relinked = true;
        // The next link lists the chats and reloads the open one anyway. It starts a streak of its
        // own: a window may take a connected link as a fresh start and drop what it was told,
        // so the next link that finds the database unreadable tells it again.
        self.db_retries.clear();
        self.db_tries = 0;
        if let Some(pending) = self.pending_open.take() {
            out.push(Effect::Emit(Event::OpenChatFailed {
                chat_id: pending.chat_id,
            }));
        }
        if let Some((_, query)) = self.active_search.take() {
            self.search_seq = self.search_seq.wrapping_add(1);
            out.push(Effect::Emit(Event::SearchResults {
                query,
                results: Vec::new(),
                unsupported: false,
                error: Some("connection lost".to_owned()),
            }));
        }
        if let Some(open) = &mut self.open {
            open.stale = true;
            open.loading_older = false;
            open.loading_newer = false;
            open.newer_probe = None;
        }
        // Every way the state loses or stops a link passes here. An upload never dispatched `send`
        // so it is safe to mark `NotSent`; a dispatched send may have gone out (`MaybeSent`), and
        // its remote temp dir waits for the next connected link to clean up.
        let mut affected_send_chats: Vec<i64> = Vec::new();
        let mut deferred = Vec::new();
        for send in &mut self.sends {
            match send.state {
                SendState::Uploading => {
                    send.state = SendState::NotSent;
                    if let SendTarget::Chat(chat_id) = send.target
                        && !affected_send_chats.contains(&chat_id)
                    {
                        affected_send_chats.push(chat_id);
                    }
                }
                SendState::Sending => {
                    send.state = SendState::MaybeSent;
                    if let SendTarget::Chat(chat_id) = send.target
                        && !affected_send_chats.contains(&chat_id)
                    {
                        affected_send_chats.push(chat_id);
                    }
                    if let Some(staged) = send.attachment.as_mut().and_then(|att| att.staged.take())
                    {
                        deferred.push(staged);
                    }
                }
                SendState::Sent | SendState::NotSent | SendState::MaybeSent => {}
            }
        }
        for staged in deferred {
            self.defer_cleanup(staged);
        }
        if let Some(chat_id) = self.claim_echoes()
            && let Some(direct) = &mut self.direct
        {
            direct.resolved_chat_id = Some(chat_id);
        }
        // Refresh affected previews before clearing `chat_cache` so any cached chat reverts to its
        // newest stored row instead of retaining a failed send preview. Callers emit `Event::Chats`
        // after their `LinkState` transition so link-state events keep priority ordering.
        let mut previews_changed = false;
        for chat_id in affected_send_chats {
            previews_changed |= self.refresh_chat_preview_for_chat(chat_id);
        }
        self.invalidate_cache();
        // The lane belonged to the child that is gone.
        self.blocked = false;
        if matches!(self.contacts, Contacts::Polling { .. }) {
            self.contacts = Contacts::Unknown;
        }
        self.contacts_refresh_pending = false;
        self.emit_contacts_loading(out);
        self.lists_waiting = 0;
        self.next_refresh = None;
        self.held.clear();
        self.chats_getting.clear();
        self.has_send_status = false;
        self.send_status_in_flight = None;
        self.send_status_poll = None;
        self.delivery_cache.clear();
        previews_changed
    }

    fn invalidate_cache(&mut self) {
        self.chat_cache.clear();
        self.prefetch_epoch = self.prefetch_epoch.wrapping_add(1);
        self.prefetch_in_flight = None;
        self.prefetch_failed.clear();
    }

    fn set_prefetch_targets(&mut self, chat_ids: &[i64]) {
        self.prefetch_targets.clear();
        for &chat_id in chat_ids {
            if !self.prefetch_targets.contains(&chat_id) {
                self.prefetch_targets.push(chat_id);
                if self.prefetch_targets.len() >= CHAT_CACHE_CAPACITY {
                    break;
                }
            }
        }
    }

    fn can_prefetch(&self) -> bool {
        self.phase == Phase::Connected
            && !self.blocked
            && !matches!(self.contacts, Contacts::Unknown | Contacts::Polling { .. })
            && !self.contacts_refresh_pending
            && self.db_tries == 0
            && self.db_retries.is_empty()
            && self.prefetch_in_flight.is_none()
            && self.send_status_in_flight.is_none()
            && self.lists_waiting == 0
            && self.pending_open.is_none()
            && self.chats_getting.is_empty()
            && self.active_search.is_none()
            && !self
                .sends
                .iter()
                .any(|s| matches!(s.state, SendState::Uploading | SendState::Sending))
            && self.open.as_ref().is_none_or(|o| {
                o.loaded && !o.stale && !o.loading_older && !o.loading_newer && !o.anchor_retrying
            })
    }

    fn pump_prefetch(&mut self, out: &mut Vec<Effect>) {
        if !self.can_prefetch() || !self.chat_cache.has_prefetch_room(&self.prefetch_targets) {
            return;
        }
        let Some(&chat_id) = self.prefetch_targets.iter().find(|&&chat_id| {
            self.chats.iter().any(|c| c.id == chat_id)
                && self
                    .open
                    .as_ref()
                    .is_none_or(|o| o.chat_id != chat_id || o.has_newer)
                && !self.chat_cache.contains_chat(chat_id)
                && !self.prefetch_failed.contains(&chat_id)
        }) else {
            return;
        };
        self.prefetch_in_flight = Some(InFlightPrefetch {
            chat_id,
            epoch: self.prefetch_epoch,
            dirty: false,
            adopted_open: None,
        });
        out.push(prefetch_request(chat_id, self.prefetch_epoch));
    }

    fn prefetch_answered(
        &mut self,
        chat_id: i64,
        epoch: u64,
        result: Option<Value>,
        out: &mut Vec<Effect>,
    ) {
        let Some(in_flight) = self
            .prefetch_in_flight
            .take_if(|f| f.chat_id == chat_id && f.epoch == epoch)
        else {
            return;
        };
        let is_adopted = in_flight.adopted_open.is_some_and(|generation| {
            self.open.as_ref().is_some_and(|open| {
                open.chat_id == chat_id && open.generation == generation && !open.has_newer
            })
        });
        let Some((full, rows)) = parse_message_batch(result) else {
            if !is_adopted {
                self.prefetch_failed.insert(chat_id);
            }
            return;
        };
        let names_changed = self.absorb_batch_meta(&rows);
        let mut previews_changed = if names_changed {
            self.refresh_known_chat_previews()
        } else {
            false
        };
        if is_adopted {
            if let Some(open) = &mut self.open {
                open.merge_rows(rows);
                if !open.loaded {
                    open.has_older = full;
                }
                open.stale = false;
                open.loaded = true;
            }
            previews_changed |= self.refresh_chat_preview_for_chat(chat_id);
            self.schedule_initial_previews(out);
        } else if !in_flight.dirty
            && epoch == self.prefetch_epoch
            && self
                .open
                .as_ref()
                .is_none_or(|open| open.chat_id != chat_id || open.has_newer)
            && !self.chat_cache.contains_chat(chat_id)
        {
            let mut loaded: Vec<Loaded> = rows.into_iter().map(Loaded::new).collect();
            loaded.sort_by_key(|m| (m.created_at, m.id));
            if let Some(is_group) = self.chat_is_group(chat_id) {
                previews_changed |= refresh_chat_preview_from_messages(
                    &mut self.chat_previews,
                    &self.names,
                    chat_id,
                    is_group,
                    &loaded,
                    &self.sends,
                );
            }
            self.chat_cache
                .insert_prefetch(chat_id, loaded, full, &self.prefetch_targets);
        }
        if names_changed || previews_changed {
            self.emit_chats(out);
        }
    }

    fn can_poll_send_status(&self) -> bool {
        self.phase == Phase::Connected
            && !self.blocked
            && self.db_tries == 0
            && self.has_send_status
            && self.send_status_in_flight.is_none()
    }

    fn next_send_status_poll(&self, created_at: Timestamp, now: Now) -> Option<Instant> {
        let age = now.wall.duration_since(created_at);
        if age < SignedDuration::from_secs(SEND_STATUS_FAST_WINDOW_SECS) {
            Some(now.mono + self.timing.send_status_fast)
        } else if age < SignedDuration::from_secs(SEND_STATUS_SLOW_WINDOW_SECS) {
            Some(now.mono + self.timing.send_status_slow)
        } else {
            None
        }
    }

    fn pump_send_status(&mut self, now: Now, out: &mut Vec<Effect>) {
        let Some(open) = self
            .open
            .as_ref()
            .filter(|o| o.loaded && !o.stale && !o.has_newer)
        else {
            self.send_status_poll = None;
            return;
        };
        let Some((_, guid, _)) = latest_trackable_outgoing(open, &self.sends) else {
            self.send_status_poll = None;
            return;
        };
        if !self.can_poll_send_status() {
            return;
        }
        let chat_id = open.chat_id;
        let generation = open.generation;
        let guid = guid.to_owned();
        let due = match &self.send_status_poll {
            Some(poll)
                if poll.chat_id == chat_id && poll.open == generation && poll.guid == guid =>
            {
                poll.next_poll.is_some_and(|at| now.mono >= at)
            }
            _ => true,
        };
        if !due {
            return;
        }
        self.send_status_seq = self.send_status_seq.wrapping_add(1);
        let seq = self.send_status_seq;
        self.send_status_in_flight = Some(InFlightSendStatus {
            chat_id,
            open: generation,
            seq,
            guid: guid.clone(),
        });
        self.send_status_poll = Some(SendStatusPoll {
            chat_id,
            open: generation,
            guid: guid.clone(),
            next_poll: None,
        });
        out.push(request(
            "message.send_status",
            Some(json!({"guid": guid})),
            Tag::SendStatus {
                chat_id,
                open: generation,
                seq,
            },
        ));
    }

    fn send_status_answered(
        &mut self,
        chat_id: i64,
        open: u64,
        seq: u64,
        result: Option<SendStatusResult>,
        now: Now,
    ) {
        let Some(in_flight) = self
            .send_status_in_flight
            .take_if(|f| f.chat_id == chat_id && f.open == open && f.seq == seq)
        else {
            return;
        };
        let Some(current_open) = self.open.as_ref().filter(|o| {
            o.chat_id == chat_id && o.generation == open && o.loaded && !o.stale && !o.has_newer
        }) else {
            return;
        };
        let Some((_, current_guid, created_at)) =
            latest_trackable_outgoing(current_open, &self.sends)
        else {
            return;
        };
        if current_guid != in_flight.guid {
            return;
        }
        let next_poll = match result {
            Some(parsed) => {
                let status = normalize_delivery(&parsed);
                if let Some(delivery) = status {
                    self.delivery_cache
                        .insert(chat_id, in_flight.guid.clone(), delivery);
                }
                if status.is_some_and(is_terminal_delivery) {
                    None
                } else {
                    self.next_send_status_poll(created_at, now)
                }
            }
            None => self.next_send_status_poll(created_at, now),
        };
        self.send_status_poll = Some(SendStatusPoll {
            chat_id,
            open,
            guid: in_flight.guid,
            next_poll,
        });
    }
}

fn is_terminal_delivery(status: DeliveryStatus) -> bool {
    matches!(
        status,
        DeliveryStatus::Read { .. } | DeliveryStatus::Failed | DeliveryStatus::SentAsSms
    )
}

/// Normalizes imsg's `message.send_status` response into the view model's receipt status.
fn normalize_delivery(result: &SendStatusResult) -> Option<DeliveryStatus> {
    let fields = result.status_fields.as_ref();
    if result.send_state.as_deref() == Some("failed") || fields.is_some_and(|f| f.error != 0) {
        return Some(DeliveryStatus::Failed);
    }
    if let Some(date_read) = fields.and_then(|f| f.date_read) {
        return Some(DeliveryStatus::Read {
            at: Some(date_read),
        });
    }
    if fields.is_some_and(|f| f.was_downgraded) {
        return Some(DeliveryStatus::SentAsSms);
    }
    let date_delivered = fields.and_then(|f| f.date_delivered);
    if result.send_state.as_deref() == Some("delivered")
        || fields.is_some_and(|f| f.is_delivered)
        || result.delivered_at.is_some()
        || date_delivered.is_some()
    {
        return Some(DeliveryStatus::Delivered {
            at: result.delivered_at.or(date_delivered),
        });
    }
    None
}

/// The latest non-unsent outgoing stored row eligible for a delivery receipt in `open`.
fn latest_trackable_outgoing<'a>(
    open: &'a Open,
    sends: &[Outgoing],
) -> Option<(i64, &'a str, Timestamp)> {
    if open.has_newer {
        return None;
    }
    let latest = open
        .messages
        .iter()
        .rev()
        .find(|m| m.from_me && !m.unsent && !m.guid.is_empty())?;
    // Suppress receipts while an active send is in flight/unsettled or a failed send is at or
    // after `latest`, while allowing earlier retained NotSent/MaybeSent rows not to mask newer
    // stored outgoing messages.
    if sends.iter().any(|s| {
        s.target == SendTarget::Chat(open.chat_id)
            && (s.at >= latest.created_at
                || matches!(
                    s.state,
                    SendState::Uploading | SendState::Sending | SendState::Sent
                ))
    }) {
        return None;
    }
    Some((latest.id, latest.guid.as_str(), latest.created_at))
}

impl Loaded {
    fn new(message: Message) -> Self {
        let unsent = message.unsent_at.is_some() || message.kind == Some(Mutation::Unsent);
        let (sender_name, sender_handle, sender) = if message.is_from_me {
            (None, None, None)
        } else {
            let name = named(message.sender_name.as_deref()).map(str::to_owned);
            let handle = named(message.sender.as_deref()).map(str::to_owned);
            let resolved = name.clone().or_else(|| handle.clone());
            (name, handle, resolved)
        };
        Self {
            id: message.id,
            guid: message.guid,
            created_at: message.created_at,
            from_me: message.is_from_me,
            sender,
            sender_name,
            sender_handle,
            // An unsent message keeps neither its text, reactions, nor attachments so withdrawn
            // content cannot stay visible or openable.
            text: if unsent {
                String::new()
            } else {
                clean_text(message.text.as_deref())
            },
            unsent,
            edited: message.edited_at.is_some(),
            reply_to: message.reply_to_guid,
            reactions: if unsent {
                Vec::new()
            } else {
                message.reactions.iter().map(ReactionEntry::new).collect()
            },
            attachments: if unsent {
                Vec::new()
            } else {
                message.attachments
            },
        }
    }

    fn resolved_sender<'a>(&'a self, names: &'a HashMap<String, String>) -> Option<&'a str> {
        self.sender_name
            .as_deref()
            .or_else(|| {
                self.sender_handle
                    .as_deref()
                    .and_then(|handle| names.get(handle).map(String::as_str))
            })
            .or(self.sender_handle.as_deref())
    }

    /// The row as drawn; `loaded` is the whole chat, for finding what a reply answers.
    fn view(
        &self,
        loaded: &[Loaded],
        previews: &HashMap<(i64, usize), PreviewState>,
        delivery: Option<DeliveryStatus>,
        reply_root: Option<&str>,
        thread_counts: &HashMap<String, u32>,
    ) -> MessageView {
        let body = if self.unsent {
            Body::Unsent
        } else if !self.text.is_empty() || !self.attachments.is_empty() {
            Body::Text(self.text.clone())
        } else {
            Body::Unsupported
        };
        let reply = if self.unsent {
            None
        } else {
            self.reply_to.as_ref().map(|guid| {
                loaded
                    .iter()
                    .find(|m| &m.guid == guid)
                    .filter(|target| !target.unsent && !target.text.is_empty())
                    .map_or(ReplyView::Unknown, |target| {
                        ReplyView::Quote(target.text.chars().take(QUOTE_CHARS).collect())
                    })
            })
        };
        let thread_id = if let Some(root) = reply_root {
            Some(root.to_owned())
        } else if !self.guid.is_empty() && thread_counts.contains_key(&self.guid) {
            Some(self.guid.clone())
        } else {
            None
        };
        let thread_reply_count = thread_id
            .as_deref()
            .and_then(|id| thread_counts.get(id))
            .copied()
            .unwrap_or(0);
        MessageView {
            key: MessageKey::Row(self.id),
            from_me: self.from_me,
            sender: self.sender.clone(),
            body,
            at: self.created_at,
            edited: self.edited,
            reply,
            reactions: fold_reactions(&self.reactions),
            attachments: self
                .attachments
                .iter()
                .enumerate()
                .map(|(index, attachment)| {
                    let preview = if is_photo(attachment) {
                        previews
                            .get(&(self.id, index))
                            .cloned()
                            .unwrap_or(PreviewState::None)
                    } else {
                        PreviewState::None
                    };
                    attachment_view(attachment, preview)
                })
                .collect(),
            send_state: None,
            delivery,
            thread_id,
            thread_reply_count,
        }
    }
}

struct ThreadIndex {
    reply_roots: Vec<Option<String>>,
    counts: HashMap<String, u32>,
}

/// Resolves each non-unsent reply to its flat thread root GUID and counts non-unsent replies per root.
fn resolve_threads(loaded: &[Loaded]) -> ThreadIndex {
    let by_guid: HashMap<&str, usize> = loaded
        .iter()
        .enumerate()
        .filter(|(_, message)| !message.guid.is_empty())
        .map(|(idx, message)| (message.guid.as_str(), idx))
        .collect();
    let mut reply_roots = Vec::with_capacity(loaded.len());
    let mut counts: HashMap<String, u32> = HashMap::new();
    for message in loaded {
        if message.unsent {
            reply_roots.push(None);
            continue;
        }
        let Some(mut target) = message.reply_to.as_deref() else {
            reply_roots.push(None);
            continue;
        };
        let mut visited = HashSet::new();
        if !message.guid.is_empty() {
            visited.insert(message.guid.as_str());
        }
        let root = loop {
            if !visited.insert(target) {
                break target;
            }
            let Some(&idx) = by_guid.get(target) else {
                break target;
            };
            match loaded[idx].reply_to.as_deref() {
                Some(next) => target = next,
                None => break loaded[idx].guid.as_str(),
            }
        };
        let root_owned = root.to_owned();
        let count = counts.entry(root_owned.clone()).or_insert(0);
        *count = count.saturating_add(1);
        reply_roots.push(Some(root_owned));
    }
    ThreadIndex {
        reply_roots,
        counts,
    }
}

impl Outgoing {
    fn is_direct_for(&self, to: &str) -> bool {
        matches!(&self.target, SendTarget::Direct(target) if handles_match(target, to))
    }

    /// "Sent" without the row's id, or "may have sent": only a row that echoes it tells more.
    fn waits_for_echo(&self) -> bool {
        match self.state {
            SendState::MaybeSent => true,
            SendState::Sent => self.id.is_none(),
            SendState::Uploading | SendState::Sending | SendState::NotSent => false,
        }
    }

    /// Whether `echo` can be this send's own row: the same chat (or a matching/new 1:1 chat for
    /// direct sends) and new since the send was asked for. When caption text was sent, matches on
    /// text (covering `AppleScript` emitting separate text and attachment rows as well as a
    /// combined row); when attachment-only, matches a fresh outgoing row carrying an attachment.
    fn could_be(&self, echo: &Echo, chats: &[Chat], direct: Option<&Direct>) -> bool {
        if Some(echo.id) <= self.after {
            return false;
        }
        let trimmed = self.text.trim();
        let content_matches = if self.attachment.is_some() && trimmed.is_empty() {
            echo.has_attachment && echo.text.is_empty()
        } else {
            echo.text == trimmed
        };
        if !content_matches {
            return false;
        }
        match &self.target {
            SendTarget::Chat(chat_id) => echo.chat_id == *chat_id,
            SendTarget::Direct(to) => match chats.iter().find(|chat| chat.id == echo.chat_id) {
                Some(chat) => {
                    let created_guid = direct
                        .filter(|d| handles_match(&d.to, to))
                        .and_then(|d| d.created_guid.as_deref());
                    direct_matches_chat(to, created_guid, chat)
                }
                // A brand-new chat is not in `chats` yet when its first watch echo arrives.
                None => true,
            },
        }
    }

    fn view(&self) -> MessageView {
        let attachments = self.attachment.as_ref().map_or_default(|att| {
            vec![AttachmentView {
                kind: att.kind,
                name: att.name.clone(),
                bytes: att.bytes,
                preview: PreviewState::None,
            }]
        });
        MessageView {
            key: MessageKey::Local(self.local),
            from_me: true,
            sender: None,
            body: Body::Text(self.text.clone()),
            at: self.at,
            edited: false,
            reply: None,
            reactions: Vec::new(),
            attachments,
            send_state: Some(self.state),
            delivery: None,
            thread_id: None,
            thread_reply_count: 0,
        }
    }
}

fn attachment_kind_for_path(path: &Path) -> AttachmentKind {
    let is_image = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "tiff" | "tif"
            )
        });
    if is_image {
        AttachmentKind::Photo
    } else {
        AttachmentKind::File
    }
}

impl ReactionEntry {
    fn new(reaction: &Reaction) -> Self {
        Self {
            kind: reaction_kind(Some(&reaction.kind), reaction.emoji.as_deref())
                .unwrap_or_default(),
            reactor: reactor(reaction.is_from_me, &reaction.sender),
        }
    }
}

/// A tapback by its name, any other reaction by its emoji, else by whatever kind imsg gave.
fn reaction_kind(kind: Option<&str>, emoji: Option<&str>) -> Option<String> {
    match kind {
        Some(kind) if TAPBACKS.contains(&kind) => Some(kind.to_owned()),
        _ => named(emoji).or(kind).map(str::to_owned),
    }
}

fn reactor(is_from_me: bool, sender: &str) -> String {
    if is_from_me {
        ME.to_owned()
    } else {
        sender.to_owned()
    }
}

impl Open {
    fn count_new(&self, rows: &[Message]) -> usize {
        rows.iter()
            .filter(|row| !self.messages.iter().any(|known| known.id == row.id))
            .count()
    }

    fn merge_rows(&mut self, rows: Vec<Message>) -> usize {
        let mut added = 0;
        for row in rows {
            let loaded = Loaded::new(row);
            if let Some(known) = self.messages.iter_mut().find(|m| m.id == loaded.id) {
                *known = loaded;
            } else {
                self.messages.push(loaded);
                added += 1;
            }
        }
        // Rows can share a timestamp, so the id settles their order.
        self.messages.sort_by_key(|m| (m.created_at, m.id));
        added
    }

    fn forward_floor(&self) -> Option<(Timestamp, i64)> {
        self.messages
            .last()
            .map(|m| (m.created_at, m.id))
            .or_else(|| self.anchor.map(|(id, at)| (at, id)))
    }

    /// Applies a reaction row to the message it answers, if that message is loaded. Each reactor
    /// holds at most one active tapback on a message, so adding a different kind replaces their
    /// previous reaction; adding one already there, or removing one that is not, changes nothing.
    fn react(&mut self, row: &Message) {
        apply_reaction(&mut self.messages, row);
    }
}

fn apply_mutation(messages: &mut [Loaded], row: Message) {
    let Some(known) = messages.iter_mut().find(|m| m.id == row.id) else {
        return;
    };
    let mut loaded = Loaded::new(row);
    // Watch rows never aggregate reactions, so an empty list means none were sent. An unsent
    // message keeps nothing: its files must not stay shown or openable.
    if !loaded.unsent && loaded.reactions.is_empty() {
        loaded.reactions = std::mem::take(&mut known.reactions);
    }
    *known = loaded;
}

fn apply_reaction(messages: &mut [Loaded], row: &Message) {
    let Some(target) = row.reacted_to_guid.as_deref().map(strip_part_prefix) else {
        return;
    };
    let Some(message) = messages.iter_mut().find(|m| m.guid == target) else {
        return;
    };
    if message.unsent {
        return;
    }
    let Some(kind) = reaction_kind(row.reaction_type.as_deref(), row.reaction_emoji.as_deref())
    else {
        return;
    };
    let entry = ReactionEntry {
        kind,
        reactor: reactor(row.is_from_me, row.sender.as_deref().unwrap_or_default()),
    };
    if row.is_reaction_add != Some(false) {
        if message.reactions.contains(&entry) {
            return;
        }
        if !entry.reactor.is_empty() {
            message
                .reactions
                .retain(|known| known.reactor != entry.reactor);
        }
        message.reactions.push(entry);
    } else if let Some(at) = message.reactions.iter().position(|known| *known == entry) {
        message.reactions.remove(at);
    }
}

/// Counts per kind, in the order each kind first appears.
fn fold_reactions(entries: &[ReactionEntry]) -> Vec<ReactionCount> {
    let mut counts: Vec<ReactionCount> = Vec::new();
    for entry in entries {
        let mine = entry.reactor == ME;
        match counts.iter_mut().find(|count| count.kind == entry.kind) {
            Some(count) => {
                count.count += 1;
                count.mine |= mine;
            }
            None => counts.push(ReactionCount {
                kind: entry.kind.clone(),
                count: 1,
                mine,
            }),
        }
    }
    counts
}

fn is_photo(attachment: &Attachment) -> bool {
    !attachment.missing
        && attachment
            .mime_type
            .as_deref()
            .is_some_and(|mime| mime.starts_with("image/"))
}

fn validate_attachment(
    attachment: &Attachment,
    attachments_dir: Option<&Path>,
) -> Result<(String, PathBuf), AttachError> {
    let Some(original) = attachment
        .original_path
        .as_deref()
        .filter(|_| !attachment.missing)
    else {
        return Err(AttachError::Missing);
    };
    // With no folder to check against, no path is trusted.
    let dir = attachments_dir.ok_or(AttachError::OutsideMessages)?;
    let path = validate(original, dir)?;
    Ok((original.to_owned(), path))
}

fn attachment_view(attachment: &Attachment, preview: PreviewState) -> AttachmentView {
    let kind = if attachment.missing {
        AttachmentKind::Missing
    } else if is_photo(attachment) {
        AttachmentKind::Photo
    } else {
        AttachmentKind::File
    };
    // The file name only: the rest of the path is the Mac's layout, not something to show.
    let name = named(attachment.transfer_name.as_deref())
        .or_else(|| {
            named(attachment.filename.as_deref()).and_then(|path| named(path.rsplit('/').next()))
        })
        .unwrap_or("attachment");
    AttachmentView {
        kind,
        name: name.to_owned(),
        bytes: attachment.total_bytes,
        preview,
    }
}

fn attachment_event(message_id: i64, index: usize, state: AttachmentState) -> Effect {
    Effect::Emit(Event::Attachment {
        message_id,
        index,
        state,
    })
}

/// Text without the attachment placeholder; empty when nothing but whitespace is left.
fn clean_text(text: Option<&str>) -> String {
    let text: String = text
        .unwrap_or_default()
        .chars()
        .filter(|&c| c != ATTACHMENT_PLACEHOLDER)
        .collect();
    if text.trim().is_empty() {
        String::new()
    } else {
        text
    }
}

/// Why the link's exit means it cannot work, when another try could not change that. Only ssh gives
/// 255 and 127 those meanings: run locally, they are imsg's own codes and the stderr is its own.
/// ssh refuses before imsg runs, so a refusal is read only from a link that never `connected`:
/// after that imsg writes to the same stderr, and a line of its own that matched would end the
/// retries for good over a dropped connection.
fn fatal_exit(
    remote: bool,
    connected: bool,
    exit: LinkExit,
    stderr_tail: Vec<String>,
) -> Option<FailReason> {
    if !remote {
        return None;
    }
    match exit {
        LinkExit::ImsgNotFound => Some(FailReason::ImsgNotFound),
        LinkExit::SshFailed
            if !connected
                && stderr_tail
                    .iter()
                    .any(|line| SSH_REFUSALS.iter().any(|refusal| line.contains(refusal))) =>
        {
            Some(FailReason::SshRefused {
                detail: stderr_tail,
            })
        }
        _ => None,
    }
}

fn anchor_end(at: Timestamp) -> Timestamp {
    at.checked_add(Duration::from_secs(1)).unwrap_or(at)
}

fn anchor_retry_end(at: Timestamp) -> Timestamp {
    at.checked_add(Duration::from_millis(1)).unwrap_or(at)
}

/// Pads `LoadOlder`'s `end` by 1 ms so `.3` formatting truncation and exclusive `< end` server
/// filters cannot skip sibling messages at the oldest loaded timestamp.
fn older_end(at: Timestamp) -> Timestamp {
    at.checked_add(Duration::from_millis(1)).unwrap_or(at)
}

fn next_expand_window(
    known_empty_up_to: Timestamp,
    step_index: usize,
    now_wall: Timestamp,
) -> Option<Timestamp> {
    let secs = *EXPAND_STEPS_SECS.get(step_index)?;
    let candidate = known_empty_up_to
        .checked_add(Duration::from_secs(u64::try_from(secs).ok()?))
        .unwrap_or(Timestamp::MAX);
    // Only clamp to an open-ended tail query when the wall clock actually lies ahead of the probe.
    if now_wall > known_empty_up_to && candidate >= now_wall {
        None
    } else {
        Some(candidate)
    }
}

fn midpoint(low: Timestamp, high: Timestamp) -> Timestamp {
    if high <= low {
        return high;
    }
    let half = high.duration_since(low) / 2;
    low.checked_add(half).unwrap_or(high)
}

fn batch_continuity(
    open: &Open,
    probe: NewerProbe,
    known_empty_up_to: Timestamp,
    rows: &[Message],
) -> Option<(bool, Timestamp)> {
    let min_row = rows.iter().min_by_key(|r| (r.created_at, r.id))?;
    let (min_ts, min_id) = (min_row.created_at, min_row.id);
    let any_in_open = rows
        .iter()
        .any(|r| open.messages.iter().any(|m| m.id == r.id));
    let reaches_empty = known_empty_up_to > probe.floor_ts && min_ts <= known_empty_up_to;
    let at_or_before_floor = (min_ts, min_id) <= (probe.floor_ts, probe.floor_id);
    Some((any_in_open || reaches_empty || at_or_before_floor, min_ts))
}

fn advance_expand_step(
    open: &mut Open,
    probe: NewerProbe,
    next_empty: Timestamp,
    next_step: usize,
    now_wall: Timestamp,
    out: &mut Vec<Effect>,
) {
    let next_end = next_expand_window(next_empty, next_step, now_wall);
    open.newer_probe = Some(NewerProbe {
        phase: ProbePhase::Expanding {
            known_empty_up_to: next_empty,
            step_index: next_step,
            window_end: next_end,
        },
        ..probe
    });
    out.push(padded_history_range_request(
        open.chat_id,
        open.generation,
        next_empty,
        next_end,
    ));
}

fn advance_bisect_left_empty(
    open: &mut Open,
    probe: NewerProbe,
    high: Timestamp,
    probe_end: Timestamp,
    steps: u8,
    out: &mut Vec<Effect>,
) {
    let next_steps = steps + 1;
    if next_steps >= MAX_BISECT || probe_end >= high {
        open.loading_newer = false;
        open.newer_probe = None;
        return;
    }
    let next_probe = if high.duration_since(probe_end) <= SignedDuration::from_millis(2) {
        high
    } else {
        midpoint(probe_end, high)
    };
    open.newer_probe = Some(NewerProbe {
        phase: ProbePhase::Bisecting {
            low: probe_end,
            high,
            probe_end: next_probe,
            steps: next_steps,
        },
        ..probe
    });
    out.push(padded_history_range_request(
        open.chat_id,
        open.generation,
        probe_end,
        Some(next_probe),
    ));
}

fn parse_message_batch(result: Option<Value>) -> Option<(bool, Vec<Message>)> {
    let Value::Array(entries) = result?.get_mut("messages")?.take() else {
        return None;
    };
    let full = entries.len() >= HISTORY_LIMIT;
    // Row by row, so one that does not parse cannot fail the page.
    let rows = entries
        .iter()
        .filter_map(|entry| Message::deserialize(entry).ok())
        .collect();
    Some((full, rows))
}

fn history_params(chat_id: i64, end: Option<Timestamp>) -> Value {
    let mut params = json!({"chat_id": chat_id, "limit": HISTORY_LIMIT, "attachments": true});
    if let Some(end) = end {
        params["end"] = format!("{end:.3}").into();
    }
    params
}

/// A `messages.history` request for a page; `end` pages back from a timestamp.
fn history_request(
    chat_id: i64,
    generation: u64,
    kind: HistoryKind,
    end: Option<Timestamp>,
) -> Effect {
    request(
        "messages.history",
        Some(history_params(chat_id, end)),
        Tag::History {
            chat_id,
            kind,
            open: generation,
        },
    )
}

fn prefetch_request(chat_id: i64, epoch: u64) -> Effect {
    request(
        "messages.history",
        Some(history_params(chat_id, None)),
        Tag::Prefetch { chat_id, epoch },
    )
}

/// A `messages.history` forward-probe request padded by 1 ms on each bound so `.3` formatting and
/// inclusive vs. exclusive server filters never drop boundary-timestamp rows.
fn padded_history_range_request(
    chat_id: i64,
    generation: u64,
    start: Timestamp,
    end: Option<Timestamp>,
) -> Effect {
    let padded_start = start.checked_sub(Duration::from_millis(1)).unwrap_or(start);
    let mut params = json!({
        "chat_id": chat_id,
        "limit": HISTORY_LIMIT,
        "attachments": true,
        "start": format!("{padded_start:.3}"),
    });
    if let Some(end) = end {
        let padded_end = end.checked_add(Duration::from_millis(1)).unwrap_or(end);
        params["end"] = format!("{padded_end:.3}").into();
    }
    request(
        "messages.history",
        Some(params),
        Tag::History {
            chat_id,
            kind: HistoryKind::Newer,
            open: generation,
        },
    )
}

fn after_request(chat_id: i64, generation: u64, since_rowid: i64) -> Effect {
    request(
        "messages.after",
        Some(json!({
            "chat_id": chat_id,
            "since_rowid": since_rowid,
            "limit": HISTORY_LIMIT,
            "attachments": true,
        })),
        Tag::After {
            chat_id,
            open: generation,
        },
    )
}

fn request(method: &'static str, params: Option<Value>, tag: Tag) -> Effect {
    Effect::Request {
        method,
        params,
        tag,
    }
}

/// A result read as `T`; `None` when it is an error or does not parse.
fn parse<T: DeserializeOwned>(result: Result<Value, RpcError>) -> Option<T> {
    serde_json::from_value(result.ok()?).ok()
}

fn stored_live_messages<'a>(
    open: Option<&'a Open>,
    chat_cache: &'a ChatCache,
    chat_id: i64,
) -> Option<&'a [Loaded]> {
    if let Some(open) = open.filter(|open| {
        open.chat_id == chat_id && !open.has_newer && (open.loaded || !open.messages.is_empty())
    }) {
        return Some(&open.messages);
    }
    chat_cache
        .entries
        .iter()
        .find(|cached| cached.chat_id == chat_id)
        .map(|cached| cached.messages.as_slice())
}

fn chat_view(
    chat: &Chat,
    names: &HashMap<String, String>,
    seen: &SeenMap,
    previews: &HashMap<i64, ChatPreview>,
) -> ChatView {
    ChatView {
        id: chat.id,
        guid: chat.guid.clone(),
        title: chat_title(chat, names),
        last_message_at: chat.last_message_at,
        last_message_preview: previews.get(&chat.id).map(|preview| preview.text.clone()),
        unread: chat.unread_count.is_some_and(|n| n > 0)
            && unseen(chat.last_message_at, seen.get(&chat.guid)),
        is_group: chat.is_group,
        known_contact: chat_is_known(chat, names),
        search_terms: chat_search_terms(chat, names),
    }
}

fn collapse_preview_text(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch == ATTACHMENT_PLACEHOLDER {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    debug_assert!(max_chars > 0);
    let mut chars = text.char_indices();
    if let Some((idx, _)) = chars.nth(max_chars - 1)
        && chars.next().is_some()
    {
        let mut out = text.get(..idx).unwrap_or(text).to_owned();
        out.push('…');
        return out;
    }
    text.to_owned()
}

fn attachment_display_name(attachment: &Attachment) -> Option<&str> {
    named(attachment.transfer_name.as_deref()).or_else(|| {
        named(attachment.filename.as_deref()).and_then(|path| named(path.rsplit('/').next()))
    })
}

fn format_attachments_summary<'a>(
    attachments: impl Iterator<Item = (AttachmentKind, Option<&'a str>)>,
) -> Option<String> {
    let mut count = 0usize;
    let mut all_photos = true;
    let mut first_kind = None;
    let mut first_name: Option<String> = None;
    for (kind, name) in attachments {
        count += 1;
        if kind != AttachmentKind::Photo {
            all_photos = false;
        }
        if count == 1 {
            first_kind = Some(kind);
            first_name = name.map(collapse_preview_text).filter(|s| !s.is_empty());
        }
    }
    if count == 0 {
        return None;
    }
    if all_photos {
        return Some(if count == 1 {
            "Photo".to_owned()
        } else {
            format!("{count} Photos")
        });
    }
    if count == 1
        && first_kind == Some(AttachmentKind::File)
        && let Some(name) = first_name
    {
        return Some(name);
    }
    Some(if count == 1 {
        "Attachment".to_owned()
    } else {
        format!("{count} Attachments")
    })
}

fn format_preview_parts<'a>(
    from_me: bool,
    sender: Option<&str>,
    unsent: bool,
    text: &str,
    attachments: impl Iterator<Item = (AttachmentKind, Option<&'a str>)>,
    is_group: bool,
) -> String {
    let content = if unsent {
        "Message unsent".to_owned()
    } else {
        let collapsed = collapse_preview_text(text);
        if collapsed.is_empty() {
            format_attachments_summary(attachments)
                .unwrap_or_else(|| "Unsupported message".to_owned())
        } else {
            collapsed
        }
    };
    let combined = if from_me {
        format!("You: {content}")
    } else if is_group
        && let Some(sender) = sender.map(collapse_preview_text).filter(|s| !s.is_empty())
    {
        format!("{sender}: {content}")
    } else {
        content
    };
    truncate_preview(&combined, PREVIEW_MAX_CHARS)
}

fn format_chat_preview(
    message: &Loaded,
    is_group: bool,
    names: &HashMap<String, String>,
) -> String {
    let attachments = message.attachments.iter().map(|att| {
        let kind = if att.missing {
            AttachmentKind::Missing
        } else if is_photo(att) {
            AttachmentKind::Photo
        } else {
            AttachmentKind::File
        };
        (kind, attachment_display_name(att))
    });
    format_preview_parts(
        message.from_me,
        message.resolved_sender(names),
        message.unsent,
        &message.text,
        attachments,
        is_group,
    )
}

fn format_outgoing_preview(send: &Outgoing) -> String {
    let attachments = send
        .attachment
        .as_ref()
        .map(|att| (att.kind, Some(att.name.as_str())))
        .into_iter();
    format_preview_parts(true, None, false, &send.text, attachments, false)
}

fn set_chat_preview(
    chat_previews: &mut HashMap<i64, ChatPreview>,
    chat_id: i64,
    message_id: Option<i64>,
    text: String,
) -> bool {
    if let Some(existing) = chat_previews.get_mut(&chat_id) {
        let changed = existing.text != text;
        existing.message_id = message_id;
        existing.text = text;
        return changed;
    }
    chat_previews.insert(chat_id, ChatPreview { message_id, text });
    true
}

fn send_is_newer_than_stored(send: &Outgoing, stored: Option<&Loaded>) -> bool {
    let Some(stored) = stored else {
        return true;
    };
    if let Some(send_id) = send.id {
        return send_id > stored.id;
    }
    if let Some(after) = send.after {
        return stored.id <= after;
    }
    send.at >= stored.created_at
}

fn refresh_chat_preview_from_messages(
    chat_previews: &mut HashMap<i64, ChatPreview>,
    names: &HashMap<String, String>,
    chat_id: i64,
    is_group: bool,
    stored: &[Loaded],
    sends: &[Outgoing],
) -> bool {
    let newest_stored = stored.last();
    let newest_send = sends.iter().rev().find(|send| {
        send.target == SendTarget::Chat(chat_id)
            && matches!(
                send.state,
                SendState::Uploading | SendState::Sending | SendState::Sent
            )
    });
    if let Some(send) = newest_send
        && send_is_newer_than_stored(send, newest_stored)
    {
        let text = format_outgoing_preview(send);
        return set_chat_preview(chat_previews, chat_id, None, text);
    }
    if let Some(message) = newest_stored {
        let text = format_chat_preview(message, is_group, names);
        return set_chat_preview(chat_previews, chat_id, Some(message.id), text);
    }
    chat_previews.remove(&chat_id).is_some()
}

/// Whether `chat` belongs to a known contact: a 1:1 chat with a contact name or learned handle,
/// or a group with a display name or at least one known participant.
fn chat_is_known(chat: &Chat, names: &HashMap<String, String>) -> bool {
    if chat.is_group {
        named(chat.display_name.as_deref()).is_some()
            || chat.participants.iter().any(|p| names.contains_key(p))
    } else {
        named(chat.contact_name.as_deref()).is_some() || names.contains_key(&chat.identifier)
    }
}

/// Space-separated handles, participant addresses, and resolved names for local chat filtering.
fn chat_search_terms<'a>(chat: &'a Chat, names: &'a HashMap<String, String>) -> String {
    let mut terms: Vec<&'a str> = Vec::new();
    let mut push = |value: Option<&'a str>| {
        if let Some(value) = named(value)
            && !terms.contains(&value)
        {
            terms.push(value);
        }
    };
    if !chat.is_group {
        push(Some(&chat.identifier));
        push(names.get(&chat.identifier).map(String::as_str));
    }
    push(chat.contact_name.as_deref());
    push(chat.display_name.as_deref());
    for participant in &chat.participants {
        push(Some(participant));
        push(names.get(participant).map(String::as_str));
    }
    terms.join(" ")
}

/// Whether the chat's newest message is newer than the last time it was seen. A chat that was
/// never seen is unseen; one seen at some point with no known time since has nothing newer.
fn unseen(last_message_at: Option<Timestamp>, seen: Option<Timestamp>) -> bool {
    seen.is_none_or(|seen| last_message_at.is_some_and(|last| last > seen))
}

/// A chat's title: its display name, else its contact's name, else imsg's `name` when it is not
/// blank and not the identifier (chats.list repeats the identifier for an unnamed group), else for
/// a group its members' learned names or handles joined by ", ", else its identifier.
pub(crate) fn chat_title(chat: &Chat, names: &HashMap<String, String>) -> String {
    let own_name = named(chat.name.as_deref()).filter(|name| *name != chat.identifier);
    if let Some(name) = named(chat.display_name.as_deref())
        .or(named(chat.contact_name.as_deref()))
        .or(own_name)
    {
        return name.to_owned();
    }
    if chat.is_group && !chat.participants.is_empty() {
        return chat
            .participants
            .iter()
            .map(|handle| names.get(handle).map_or(handle.as_str(), String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
    }
    if !chat.is_group
        && let Some(name) = names.get(&chat.identifier)
    {
        return name.clone();
    }
    chat.identifier.clone()
}

/// Whether `chat` is the 1:1 chat corresponding to a direct send to `to` (matching by exact
/// `created_guid` when known, else by normalized handle).
fn direct_matches_chat(to: &str, created_guid: Option<&str>, chat: &Chat) -> bool {
    if chat.is_group {
        return false;
    }
    created_guid.is_some_and(|guid| chat.guid == guid) || handles_match(&chat.identifier, to)
}

/// Whether two 1:1 handles refer to the same recipient: ASCII case-insensitive equality for
/// emails, or matching ASCII digits (with US 10-digit vs `1` + 10-digit equivalence when the
/// 10-digit side does not carry an explicit leading `+`) for phone-only inputs.
#[must_use]
pub fn handles_match(a: &str, b: &str) -> bool {
    if a.chars().any(char::is_control) || b.chars().any(char::is_control) {
        return false;
    }
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.contains('@') || b.contains('@') {
        return !a.chars().any(char::is_whitespace)
            && !b.chars().any(char::is_whitespace)
            && a.eq_ignore_ascii_case(b);
    }
    let phone_chars = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '(' | ')' | '.' | ' '))
    };
    if !phone_chars(a) || !phone_chars(b) {
        return false;
    }
    let digits_a: Vec<u8> = a.bytes().filter(u8::is_ascii_digit).collect();
    let digits_b: Vec<u8> = b.bytes().filter(u8::is_ascii_digit).collect();
    if digits_a.is_empty() || digits_b.is_empty() {
        return false;
    }
    if digits_a == digits_b {
        return true;
    }
    let plus_a = a.starts_with('+');
    let plus_b = b.starts_with('+');
    (digits_a.len() == 11 && digits_a[0] == b'1' && !plus_b && digits_a[1..] == digits_b[..])
        || (digits_b.len() == 11 && digits_b[0] == b'1' && !plus_a && digits_b[1..] == digits_a[..])
}

/// imsg sends an empty name for a chat that has none, so a blank name counts as absent.
fn named(name: Option<&str>) -> Option<&str> {
    name.filter(|name| !name.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;
    use crate::imsg::link::LinkExit;
    use crate::imsg::types::parse_notification;
    use crate::test_support::fixture;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// A state with the default timing, and a clock the test moves by hand.
    struct Run {
        state: State,
        t0: Instant,
        at: Duration,
        wall_base: Timestamp,
    }

    impl Run {
        fn new() -> Self {
            Self::with(false)
        }

        /// A state whose imsg runs on the Mac, behind ssh.
        fn over_ssh() -> Self {
            Self::with(true)
        }

        fn with(remote: bool) -> Self {
            let config = StateConfig {
                timing: Timing::default(),
                read_only: false,
                remote,
                cache_dir: PathBuf::from("/synthetic/cache"),
                seen: SeenMap::default(),
                previews: None,
            };
            Self {
                state: State::new(config),
                t0: Instant::now(),
                at: Duration::ZERO,
                wall_base: Timestamp::UNIX_EPOCH,
            }
        }

        /// The tag of a history request for the chat open now.
        fn tag(&self, chat_id: i64, older: bool) -> Tag {
            let open = self.state.open.as_ref().map_or(0, |open| open.generation);
            history_tag(chat_id, older, open)
        }

        /// The tag of the latest `chats.list` request issued by this state.
        fn list_tag(&self) -> Tag {
            Tag::ChatsList {
                seq: self.state.chats_list_seq,
            }
        }

        /// The tag of the latest `chats.get` request for `chat_id`.
        fn get_tag(&self, chat_id: i64) -> Tag {
            Tag::ChatsGet {
                chat_id,
                seq: self
                    .state
                    .chats_getting
                    .get(&chat_id)
                    .copied()
                    .unwrap_or(self.state.chats_get_seq),
            }
        }

        fn now(&self) -> Now {
            Now {
                mono: self.t0 + self.at,
                wall: self.wall_base.checked_add(self.at).unwrap(),
            }
        }

        fn start(&mut self) -> Vec<Effect> {
            let now = self.now();
            self.state.start(now)
        }

        fn handle(&mut self, input: Input) -> Vec<Effect> {
            let now = self.now();
            self.state.handle(input, now)
        }

        fn answer(&mut self, tag: Tag, result: Value) -> Vec<Effect> {
            self.handle(Input::Link(LinkEvent::Response {
                tag,
                result: Ok(result),
            }))
        }

        fn refuse(&mut self, tag: Tag) -> Vec<Effect> {
            self.answer_error(
                tag,
                RpcError {
                    code: -32603,
                    message: "synthetic failure".to_owned(),
                    data: None,
                },
            )
        }

        fn answer_error(&mut self, tag: Tag, error: RpcError) -> Vec<Effect> {
            self.handle(Input::Link(LinkEvent::Response {
                tag,
                result: Err(error),
            }))
        }

        /// Ticks once, `at` after the start.
        fn tick_at(&mut self, at: Duration) -> Vec<Effect> {
            self.at = at;
            self.handle(Input::Tick)
        }

        /// Ticks every second after the current time, through `until`.
        fn ticks_until(&mut self, until: Duration) -> Vec<Effect> {
            let mut effects = Vec::new();
            while self.at + secs(1) <= until {
                effects.extend(self.tick_at(self.at + secs(1)));
            }
            effects
        }

        /// Starts the link and answers its startup `status` with `status` and its subscribe with
        /// success. The startup `chats.list` stays unanswered.
        fn connect(&mut self, status: Value) -> Vec<Effect> {
            let mut effects = self.start();
            effects.extend(self.handle(Input::LinkStarted));
            effects.extend(self.answer(Tag::Status(StatusFor::Startup), status));
            effects.extend(self.answer(Tag::Subscribe, json!({"subscription": 1})));
            effects
        }
    }

    fn requests(effects: &[Effect]) -> Vec<(&str, Option<Value>)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Request { method, params, .. } => Some((*method, params.clone())),
                _ => None,
            })
            .collect()
    }

    fn tags(effects: &[Effect]) -> Vec<Tag> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Request { tag, .. } => Some(*tag),
                _ => None,
            })
            .collect()
    }

    fn events(effects: &[Effect]) -> Vec<&Event> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Emit(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    fn ready() -> Value {
        fixture("status-ready.json")
    }

    fn pending() -> Value {
        fixture("status-contacts-pending.json")
    }

    fn chats() -> Value {
        fixture("chats.json")
    }

    const STARTUP: Tag = Tag::Status(StatusFor::Startup);
    const CONTACTS: Tag = Tag::Status(StatusFor::Contacts);

    fn subscribe_params() -> Value {
        json!({"attachments": true, "include_reactions": true})
    }

    fn list_params() -> Value {
        json!({"limit": 100})
    }

    fn ended() -> Input {
        Input::Link(LinkEvent::Ended {
            exit: LinkExit::SshFailed,
            stderr_tail: Vec::new(),
            unanswered: Vec::new(),
        })
    }

    /// The link ended as `exit`, with `stderr` as the last lines of its stderr.
    fn ended_with(exit: LinkExit, stderr: &[&str]) -> Input {
        Input::Link(LinkEvent::Ended {
            exit,
            stderr_tail: stderr.iter().map(|line| (*line).to_owned()).collect(),
            unanswered: Vec::new(),
        })
    }

    /// The first try after a drop.
    fn reconnecting() -> Effect {
        reconnecting_in(1, secs(1))
    }

    fn reconnecting_in(attempt: u32, retry_in: Duration) -> Effect {
        Effect::Emit(Event::Link(LinkState::Reconnecting { attempt, retry_in }))
    }

    fn failed(reason: FailReason) -> Effect {
        Effect::Emit(Event::Link(LinkState::Failed { reason }))
    }

    fn rpc_error(code: i64) -> RpcError {
        RpcError {
            code,
            message: "synthetic error".to_owned(),
            data: None,
        }
    }

    fn reconnect() -> Input {
        Input::Action(Action::Reconnect)
    }

    /// Runs the startup of the link the last `StartLink` asked for, through the subscription's
    /// answer; returns what that answer did.
    fn link_up(run: &mut Run) -> Vec<Effect> {
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        run.answer(Tag::Subscribe, json!({"subscription": 2}))
    }

    fn chat(value: Value) -> Chat {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn startup_sends_status_then_subscribe_and_list() {
        let mut run = Run::new();
        assert_eq!(
            run.start(),
            [
                Effect::StartLink,
                Effect::Emit(Event::Link(LinkState::Connecting))
            ]
        );

        let effects = run.handle(Input::LinkStarted);
        assert_eq!(requests(&effects), [("status", None)]);
        assert_eq!(tags(&effects), [STARTUP]);

        let effects = run.answer(STARTUP, ready());
        assert_eq!(
            requests(&effects),
            [
                ("watch.subscribe", Some(subscribe_params())),
                ("chats.list", Some(list_params()))
            ]
        );
        assert_eq!(tags(&effects), [Tag::Subscribe, run.list_tag()]);
        // Connected waits for the watch feed: until it answers, no new message can arrive.
        assert!(events(&effects).is_empty(), "{effects:?}");

        let effects = run.answer(Tag::Subscribe, json!({"subscription": 1}));
        assert_eq!(effects, [Effect::Emit(Event::Link(LinkState::Connected))]);
    }

    #[test]
    fn missing_required_method_is_fatal() {
        let mut status = ready();
        // `supported_methods` still lists send; only `methods` counts.
        status["methods"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m != "send");
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        assert_eq!(
            run.answer(STARTUP, status),
            [
                Effect::Emit(Event::Link(LinkState::Failed {
                    reason: FailReason::MissingMethod("send".to_owned())
                })),
                Effect::StopLink,
            ]
        );
        // The stopped link still reports its end, which must not start it again.
        let mut later = run.handle(ended());
        later.extend(run.ticks_until(secs(120)));
        assert!(later.is_empty(), "{later:?}");
    }

    #[test]
    fn never_calls_bridge_or_read_methods() {
        let mut status = pending();
        let mut everything = status["methods"].as_array().unwrap().clone();
        everything.extend(
            [
                "typing",
                "read",
                "tapback",
                "send.rich",
                "bridge.events.subscribe",
                "messages.search",
            ]
            .map(Value::from),
        );
        status["methods"] = Value::from(everything.clone());
        status["supported_methods"] = Value::from(everything);

        let mut run = Run::new();
        let mut effects = run.connect(status);
        effects.extend(run.answer(run.list_tag(), chats()));
        effects.extend(run.ticks_until(secs(2)));
        effects.extend(run.answer(CONTACTS, ready()));
        effects.extend(run.answer(run.list_tag(), chats()));
        effects.extend(run.ticks_until(secs(180)));

        let called: BTreeSet<&str> = requests(&effects).into_iter().map(|(m, _)| m).collect();
        assert_eq!(
            called,
            BTreeSet::from(["chats.list", "status", "watch.subscribe"])
        );
    }

    #[test]
    fn contacts_warm_up_refetches_chats() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats());
        let early = run.tick_at(secs(1));
        assert!(early.is_empty(), "{early:?}");

        let poll = run.tick_at(secs(2));
        assert_eq!(requests(&poll), [("status", None)]);
        assert_eq!(tags(&poll), [CONTACTS]);

        let effects = run.answer(CONTACTS, ready());
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
        // Names are in, so polling stops.
        run.answer(run.list_tag(), chats());
        let later = run.ticks_until(secs(30));
        assert!(later.is_empty(), "{later:?}");
    }

    #[test]
    fn contacts_give_up_after_a_minute() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats());
        let mut notices = Vec::new();
        let mut polls = 0;
        for s in 1..=61 {
            let effects = run.tick_at(secs(s));
            if tags(&effects).contains(&CONTACTS) {
                polls += 1;
                run.answer(CONTACTS, pending());
            }
            notices.extend(events(&effects).into_iter().cloned());
        }
        assert_eq!(
            notices,
            [
                Event::ContactsLoading(false),
                Event::Notice(Notice::ContactsUnavailable)
            ]
        );
        // One every 2 s while the minute lasts.
        assert_eq!(polls, 29);

        let later = run.ticks_until(secs(180));
        assert!(!tags(&later).contains(&CONTACTS), "{later:?}");
        assert!(events(&later).is_empty(), "{later:?}");
    }

    #[test]
    fn waiting_contacts_poll_is_not_repeated() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats());
        assert_eq!(tags(&run.ticks_until(secs(2))), [CONTACTS]);
        let unanswered = run.ticks_until(secs(9));
        assert!(unanswered.is_empty(), "{unanswered:?}");
        run.answer(CONTACTS, pending());
        assert_eq!(tags(&run.tick_at(secs(10))), [CONTACTS]);
    }

    #[test]
    fn chats_sorted_newest_first_and_emitted_once() {
        let mut list = chats();
        list["chats"].as_array_mut().unwrap().reverse();
        let mut run = Run::new();
        run.connect(ready());

        let effects = run.answer(run.list_tag(), list.clone());
        let emitted = events(&effects);
        let [Event::Chats(views)] = &emitted[..] else {
            panic!("no chat list: {effects:?}");
        };
        let ids: Vec<i64> = views.iter().map(|v| v.id).collect();
        assert_eq!(ids, [1, 2, 3, 4]);
        let titles: Vec<&str> = views.iter().map(|v| v.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Alex Example",
                "Weekend plans",
                "+15555550102, +15555550103",
                "sam@example.com"
            ]
        );
        let unread: Vec<bool> = views.iter().map(|v| v.unread).collect();
        assert_eq!(unread, [true, false, false, false]);

        run.tick_at(secs(60));
        let again = run.answer(run.list_tag(), list.clone());
        assert!(events(&again).is_empty(), "{again:?}");

        // Reversed, the first entry is chat 4.
        run.tick_at(secs(120));
        list["chats"][0]["unread_count"] = json!(1);
        let changed = run.answer(run.list_tag(), list);
        assert!(
            matches!(events(&changed)[..], [Event::Chats(_)]),
            "{changed:?}"
        );
    }

    #[test]
    fn unreadable_chat_is_skipped() {
        let mut list = chats();
        list["chats"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "not a number"}));
        let mut run = Run::new();
        run.connect(ready());
        let effects = run.answer(run.list_tag(), list);
        let emitted = events(&effects);
        let [Event::Chats(views)] = &emitted[..] else {
            panic!("no chat list: {effects:?}");
        };
        assert_eq!(views.len(), 4);
    }

    #[test]
    fn title_rules() {
        let learned = HashMap::from([("+15555550102".to_owned(), "Jordan Example".to_owned())]);
        let own_name = chat(json!({
            "id": 1, "guid": "G1", "identifier": "+15555550101",
            "display_name": "Book club", "contact_name": "Alex Example",
        }));
        assert_eq!(chat_title(&own_name, &learned), "Book club");
        let contact = chat(json!({
            "id": 2, "guid": "G2", "identifier": "+15555550101",
            "display_name": "", "contact_name": "Alex Example",
        }));
        assert_eq!(chat_title(&contact, &learned), "Alex Example");
        let group = chat(json!({
            "id": 3, "guid": "G3", "identifier": "chat000000000000003", "display_name": "",
            "is_group": true, "participants": ["+15555550102", "+15555550103"],
        }));
        assert_eq!(chat_title(&group, &learned), "Jordan Example, +15555550103");
        let direct = chat(json!({
            "id": 4, "guid": "G4", "identifier": "sam@example.com", "contact_name": "",
            "participants": ["sam@example.com"],
        }));
        assert_eq!(chat_title(&direct, &learned), "sam@example.com");
        let empty_group = chat(json!({
            "id": 5, "guid": "G5", "identifier": "chat000000000000005", "is_group": true,
        }));
        assert_eq!(chat_title(&empty_group, &learned), "chat000000000000005");
    }

    #[test]
    fn chat_title_takes_the_name_chats_get_gives() {
        let group = chat(json!({
            "id": 6, "guid": "G6", "identifier": "chat000000000000006", "name": "Weekend plans",
            "is_group": true, "participants": ["+15555550102", "+15555550103"],
        }));
        assert_eq!(chat_title(&group, &HashMap::new()), "Weekend plans");
    }

    #[test]
    fn a_name_equal_to_the_identifier_is_not_a_title() {
        let group = chat(json!({
            "id": 6, "guid": "G6", "identifier": "chat000000000000006",
            "name": "chat000000000000006", "is_group": true,
            "participants": ["+15555550102", "+15555550103"],
        }));
        assert_eq!(
            chat_title(&group, &HashMap::new()),
            "+15555550102, +15555550103"
        );
    }

    #[test]
    fn chats_refresh_every_minute() {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(run.list_tag(), chats());
        let early = run.ticks_until(secs(59));
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(
            requests(&run.tick_at(secs(60))),
            [("chats.list", Some(list_params()))]
        );
        // An unanswered list is not asked for again on top of itself.
        let waiting = run.ticks_until(secs(130));
        assert!(waiting.is_empty(), "{waiting:?}");
        run.answer(run.list_tag(), chats());
        assert_eq!(
            requests(&run.tick_at(secs(131))),
            [("chats.list", Some(list_params()))]
        );
    }

    #[test]
    fn link_end_starts_it_again_after_backoff_start() {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(run.list_tag(), chats());
        run.at = secs(10);
        assert_eq!(run.handle(ended()), [reconnecting()]);
        let early = run.tick_at(Duration::from_millis(10_500));
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(run.tick_at(secs(11)), [Effect::StartLink]);

        // The same startup again. No row is known yet, so the subscription has no since_rowid.
        assert_eq!(
            requests(&run.handle(Input::LinkStarted)),
            [("status", None)]
        );
        assert_eq!(
            requests(&run.answer(STARTUP, ready())),
            [
                ("watch.subscribe", Some(subscribe_params())),
                ("chats.list", Some(list_params()))
            ]
        );
        assert_eq!(
            run.answer(Tag::Subscribe, json!({"subscription": 2})),
            [Effect::Emit(Event::Link(LinkState::Connected))]
        );
    }

    #[test]
    fn resubscribe_uses_max_rowid() {
        let mut run = ready_run();
        run.handle(live(incoming(1, 301, "2026-12-09T13:00:00.000Z")));
        // A row delivered late does not move the cursor back.
        run.handle(live(incoming(2, 299, "2026-12-09T12:59:00.000Z")));
        run.handle(ended());
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);
        run.handle(Input::LinkStarted);
        let effects = run.answer(STARTUP, ready());
        assert_eq!(
            requests(&effects)[0],
            (
                "watch.subscribe",
                Some(json!({"attachments": true, "include_reactions": true, "since_rowid": 301}))
            )
        );
    }

    #[test]
    fn backoff_doubles_to_thirty() {
        let mut run = Run::new();
        run.connect(ready());
        let mut effects = run.handle(ended());
        for (attempt, wait) in (1..).zip([1, 2, 4, 8, 16, 30, 30]) {
            assert_eq!(effects, [reconnecting_in(attempt, secs(wait))]);
            let dropped = run.at;
            let early = run.tick_at(dropped + Duration::from_millis(wait * 1000 - 500));
            assert!(early.is_empty(), "{early:?}");
            assert_eq!(run.tick_at(dropped + secs(wait)), [Effect::StartLink]);
            // Each new link starts, then drops before it connects.
            run.handle(Input::LinkStarted);
            effects = run.handle(ended());
        }
    }

    #[test]
    fn backoff_resets_after_a_good_minute() {
        let mut run = Run::new();
        run.connect(ready());
        assert_eq!(run.handle(ended()), [reconnecting()]);
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);
        link_up(&mut run);
        // Connected at 1 s and lost a second short of a minute later: the waits go on growing.
        run.at = secs(60);
        assert_eq!(run.handle(ended()), [reconnecting_in(2, secs(2))]);
        assert_eq!(run.ticks_until(secs(62)), [Effect::StartLink]);
        link_up(&mut run);
        // Connected at 62 s and lost a full minute later: back to the first wait.
        run.at = secs(122);
        assert_eq!(run.handle(ended()), [reconnecting()]);
    }

    #[test]
    fn auth_failure_is_fatal() {
        let refusals = [
            "synthetic@synthetic-mac: Permission denied (publickey).",
            "Host key verification failed.",
            "ssh: Could not resolve hostname synthetic-mac: Name or service not known",
            "Received disconnect from synthetic-mac port 22:2: Too many authentication failures",
            "Bad owner or permissions on /home/synthetic/.ssh/config",
            "Unable to negotiate with synthetic-mac port 22: no matching host key type found.",
        ];
        for refusal in refusals {
            let mut run = Run::over_ssh();
            run.start();
            run.handle(Input::LinkStarted);
            let tail = ["synthetic banner", refusal];
            assert_eq!(
                run.handle(ended_with(LinkExit::SshFailed, &tail)),
                [failed(FailReason::SshRefused {
                    detail: tail.map(str::to_owned).to_vec()
                })]
            );
            let later = run.ticks_until(secs(120));
            assert!(later.is_empty(), "{later:?}");
        }

        // Any other ssh failure, such as a dropped connection, is worth another try.
        let mut run = Run::over_ssh();
        run.connect(ready());
        let dropped = ended_with(
            LinkExit::SshFailed,
            &["Connection to synthetic-mac closed by remote host."],
        );
        assert_eq!(run.handle(dropped), [reconnecting()]);
    }

    #[test]
    fn a_refusal_line_after_connecting_retries() {
        // ssh refuses before imsg runs, and once it runs imsg writes to the same stderr: a link
        // that connected and then ends with 255 lost its connection, whatever the tail says.
        let mut run = Run::over_ssh();
        run.connect(ready());
        let tail = ["synthetic imsg: Permission denied"];
        assert_eq!(
            run.handle(ended_with(LinkExit::SshFailed, &tail)),
            [reconnecting()]
        );
    }

    #[test]
    fn local_exits_always_retry() {
        // Without ssh, 255 and 127 are imsg's own exit codes, and its stderr is not ssh's.
        for exit in [LinkExit::SshFailed, LinkExit::ImsgNotFound] {
            let mut run = Run::new();
            run.connect(ready());
            assert_eq!(
                run.handle(ended_with(exit, &["Permission denied"])),
                [reconnecting()]
            );
        }
    }

    #[test]
    fn link_end_stops_polling_and_refreshing() {
        let mut run = Run::new();
        run.connect(pending());
        run.at = Duration::from_millis(500);
        assert_eq!(
            run.handle(ended()),
            [Effect::Emit(Event::ContactsLoading(false)), reconnecting()]
        );
        // The poll due at 2 s and the refresh due at 60 s die with the link.
        assert_eq!(
            run.tick_at(Duration::from_millis(1500)),
            [Effect::StartLink]
        );
        let quiet = run.ticks_until(secs(90));
        assert!(quiet.is_empty(), "{quiet:?}");
    }

    #[test]
    fn imsg_missing_is_fatal() {
        let mut run = Run::new();
        run.start();
        assert_eq!(
            run.handle(Input::SpawnFailed { not_found: true }),
            [failed(FailReason::ImsgNotFound)]
        );
        let later = run.ticks_until(secs(120));
        assert!(later.is_empty(), "{later:?}");

        // Over ssh, the remote shell exits 127 when nothing runs at the imsg path.
        let mut run = Run::over_ssh();
        run.start();
        run.handle(Input::LinkStarted);
        assert_eq!(
            run.handle(ended_with(
                LinkExit::ImsgNotFound,
                &["sh: imsg: command not found"]
            )),
            [failed(FailReason::ImsgNotFound)]
        );
        let later = run.ticks_until(secs(120));
        assert!(later.is_empty(), "{later:?}");

        // Over ssh, the program that cannot be found is ssh itself.
        let mut run = Run::over_ssh();
        run.start();
        assert_eq!(
            run.handle(Input::SpawnFailed { not_found: true }),
            [failed(FailReason::SshNotFound)]
        );
        let later = run.ticks_until(secs(120));
        assert!(later.is_empty(), "{later:?}");
    }

    #[test]
    fn other_spawn_failure_retries() {
        let mut run = Run::new();
        run.start();
        assert_eq!(
            run.handle(Input::SpawnFailed { not_found: false }),
            [reconnecting()]
        );
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);
        assert_eq!(
            run.handle(Input::SpawnFailed { not_found: false }),
            [reconnecting_in(2, secs(2))]
        );
    }

    #[test]
    fn failed_startup_restarts_the_link() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        assert_eq!(run.refuse(STARTUP), [Effect::StopLink, reconnecting()]);
        // The stopped link's end does not count as a second loss.
        let end = run.handle(ended());
        assert!(end.is_empty(), "{end:?}");
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);

        run.handle(Input::LinkStarted);
        assert_eq!(
            run.answer(STARTUP, json!({"methods": []})),
            [Effect::StopLink, reconnecting_in(2, secs(2))]
        );
        assert_eq!(run.ticks_until(secs(3)), [Effect::StartLink]);
        // Nor when it comes after the next start.
        let late = run.handle(ended());
        assert!(late.is_empty(), "{late:?}");

        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        assert_eq!(
            run.refuse(Tag::Subscribe),
            [Effect::StopLink, reconnecting_in(3, secs(4))]
        );
    }

    #[test]
    fn a_startup_request_imsg_cannot_take_is_fatal() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        assert_eq!(
            run.answer_error(STARTUP, rpc_error(-32601)),
            [
                failed(FailReason::MissingMethod("status".to_owned())),
                Effect::StopLink
            ]
        );
        let later = run.ticks_until(secs(120));
        assert!(later.is_empty(), "{later:?}");

        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        assert_eq!(
            run.answer_error(Tag::Subscribe, rpc_error(-32602)),
            [
                failed(FailReason::Incompatible {
                    method: "watch.subscribe".to_owned()
                }),
                Effect::StopLink
            ]
        );
        let later = run.ticks_until(secs(120));
        assert!(later.is_empty(), "{later:?}");

        // After an overflow, what imsg refused may be the cursor the overflow named: the startup
        // that follows subscribes from the state's own cursor, and decides.
        let mut run = ready_run();
        run.handle(notify(&fixture("notify-overflow.json")));
        assert_eq!(
            run.answer_error(Tag::Subscribe, rpc_error(-32602)),
            [Effect::StopLink, reconnecting()]
        );
    }

    #[test]
    fn reconnect_action_skips_the_wait() {
        let mut run = Run::new();
        run.connect(ready());
        // A link that is up has no wait to skip.
        let up = run.handle(reconnect());
        assert!(up.is_empty(), "{up:?}");

        run.handle(ended());
        run.at = Duration::from_millis(200);
        assert_eq!(
            run.handle(reconnect()),
            [Effect::StartLink, reconnecting_in(1, Duration::ZERO)]
        );
        // Nor does one already starting, and the wait it skipped starts nothing later.
        let starting = run.handle(reconnect());
        assert!(starting.is_empty(), "{starting:?}");
        let later = run.ticks_until(secs(5));
        assert!(later.is_empty(), "{later:?}");

        // A failure no wait would fix is tried again too, as the next try.
        assert_eq!(
            run.handle(Input::SpawnFailed { not_found: true }),
            [failed(FailReason::ImsgNotFound)]
        );
        assert_eq!(
            run.handle(reconnect()),
            [Effect::StartLink, reconnecting_in(2, Duration::ZERO)]
        );
        assert_eq!(
            link_up(&mut run),
            [Effect::Emit(Event::Link(LinkState::Connected))]
        );
    }

    fn not_sent(tag: Tag) -> Input {
        Input::RequestFailed {
            tag,
            error: LinkError::Closed,
        }
    }

    #[test]
    fn a_startup_request_not_sent_restarts_the_link() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        assert_eq!(
            run.handle(not_sent(STARTUP)),
            [Effect::StopLink, reconnecting()]
        );
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);

        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        let busy = Input::RequestFailed {
            tag: Tag::Subscribe,
            error: LinkError::Busy,
        };
        assert_eq!(
            run.handle(busy),
            [Effect::StopLink, reconnecting_in(2, secs(2))]
        );
    }

    #[test]
    fn a_list_not_sent_does_not_hold_up_the_refresh() {
        let mut run = Run::new();
        run.connect(ready());
        let effects = run.handle(not_sent(run.list_tag()));
        assert!(effects.is_empty(), "{effects:?}");
        let early = run.ticks_until(secs(59));
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(
            requests(&run.tick_at(secs(60))),
            [("chats.list", Some(list_params()))]
        );
    }

    #[test]
    fn a_contacts_poll_not_sent_is_asked_again() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats());
        assert_eq!(tags(&run.ticks_until(secs(2))), [CONTACTS]);
        run.handle(not_sent(CONTACTS));
        assert_eq!(tags(&run.tick_at(secs(4))), [CONTACTS]);
    }

    #[test]
    fn a_chat_fetch_not_sent_drops_the_held_rows() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        let effects = run.handle(not_sent(run.get_tag(9)));
        assert!(effects.is_empty(), "{effects:?}");
        assert!(run.state.held.is_empty());
        let effects = run.handle(live(incoming(9, 401, "2026-12-09T13:01:00.000Z")));
        assert_eq!(tags(&effects), [run.get_tag(9)]);
    }

    #[test]
    fn an_older_page_lost_with_the_link_can_be_asked_again() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..150));
        assert_eq!(
            tags(&run.handle(Input::Action(Action::LoadOlder))),
            [run.tag(1, true)]
        );
        // The page's answer dies with the link: nothing from a gone link reaches the state.
        run.handle(ended());
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        run.answer(Tag::Subscribe, json!({"subscription": 2}));
        assert_eq!(
            tags(&run.handle(Input::Action(Action::LoadOlder))),
            [run.tag(1, true)]
        );
    }

    #[test]
    fn a_history_page_not_sent_stops_loading() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..150));
        run.handle(Input::Action(Action::LoadOlder));
        let effects = run.handle(not_sent(run.tag(1, true)));
        let view = conversation(&effects).unwrap();
        assert!(view.has_older && !view.loading_older);
        assert_eq!(
            requests(&run.handle(Input::Action(Action::LoadOlder))).len(),
            1
        );
    }

    fn at(id: i64) -> String {
        Timestamp::from_second(1_800_000_000 + id * 60)
            .unwrap()
            .to_string()
    }

    fn row(id: i64, text: &str) -> Value {
        json!({
            "id": id, "chat_id": 1, "guid": format!("M{id}"), "sender": "+15555550101",
            "is_from_me": false, "text": text, "created_at": at(id),
        })
    }

    fn page(ids: std::ops::Range<i64>) -> Value {
        json!({"messages": ids.map(|id| row(id, "hello")).collect::<Vec<_>>()})
    }

    fn history_tag(chat_id: i64, older: bool, open: u64) -> Tag {
        let kind = if older {
            HistoryKind::Older
        } else {
            HistoryKind::Initial
        };
        history_kind_tag(chat_id, kind, open)
    }

    fn open(chat_id: i64) -> Input {
        Input::Action(Action::OpenChat { chat_id })
    }

    /// Connects with the chat list answered, so chats 1 to 4 can be opened.
    fn ready_run() -> Run {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(run.list_tag(), chats());
        run
    }

    /// The last conversation among the events, if any.
    fn conversation(effects: &[Effect]) -> Option<ConversationView> {
        events(effects)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                Event::Conversation(view) => view.clone(),
                _ => None,
            })
    }

    fn opened(run: &mut Run, chat_id: i64, history: Value) -> ConversationView {
        run.handle(open(chat_id));
        let effects = run.answer(run.tag(chat_id, false), history);
        conversation(&effects).expect("no conversation")
    }

    fn ids(view: &ConversationView) -> Vec<i64> {
        view.messages
            .iter()
            .map(|m| match m.key {
                MessageKey::Row(id) => id,
                MessageKey::Local(_) => panic!("local row"),
            })
            .collect()
    }

    #[test]
    fn open_chat_requests_history() {
        let mut run = ready_run();
        let effects = run.handle(open(1));
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({"chat_id": 1, "limit": 50, "attachments": true}))
            )]
        );
        assert_eq!(tags(&effects), [history_tag(1, false, 1)]);
    }

    #[test]
    fn open_chat_not_in_the_list_reports_failure_without_chats_get() {
        let mut status = ready();
        status["methods"] = json!([
            "status",
            "watch.subscribe",
            "chats.list",
            "messages.history",
            "send"
        ]);
        let mut run = Run::new();
        run.connect(status);
        run.answer(run.list_tag(), chats());
        let effects = run.handle(open(99));
        assert_eq!(
            effects,
            [Effect::Emit(Event::OpenChatFailed { chat_id: 99 })]
        );
    }

    #[test]
    fn open_shows_the_chat_then_its_messages() {
        let mut run = ready_run();
        let first = run.handle(open(2));
        let empty = conversation(&first).expect("no conversation");
        assert_eq!(empty.title, "Weekend plans");
        assert!(empty.is_group);
        assert_eq!(empty.messages.len(), 0);
        assert!(!empty.has_older && !empty.loading_older);

        let loaded = conversation(&run.answer(run.tag(2, false), fixture("history-group.json")))
            .expect("no conversation");
        assert_eq!(ids(&loaded), [201, 202, 203, 204]);
        assert_eq!(loaded.chat_id, 2);
        assert!(!loaded.has_older, "four rows is not a full page");
    }

    #[test]
    fn load_older_uses_end_and_dedupes() {
        let mut run = ready_run();
        let first = opened(&mut run, 1, page(100..150));
        assert!(first.has_older);
        assert_eq!(ids(&first).len(), 50);

        let effects = run.handle(Input::Action(Action::LoadOlder));
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(
                    json!({"chat_id": 1, "limit": 50, "attachments": true, "end": "2027-01-15T09:40:00.001Z"})
                )
            )]
        );
        assert_eq!(tags(&effects), [history_tag(1, true, 1)]);
        let loading = conversation(&effects).expect("no conversation");
        assert!(loading.loading_older);

        // Two rows of this page are already loaded.
        let view = conversation(&run.answer(run.tag(1, true), page(52..102))).unwrap();
        assert_eq!(ids(&view), (52..150).collect::<Vec<_>>());
        assert!(view.has_older);
        assert!(!view.loading_older);
    }

    #[test]
    fn rows_with_one_time_sort_by_id() {
        let mut run = ready_run();
        let mut rows = vec![row(7, "b"), row(5, "a")];
        rows[0]["created_at"] = json!(at(5));
        let view = opened(&mut run, 1, json!({"messages": rows}));
        assert_eq!(ids(&view), [5, 7]);
    }

    #[test]
    fn load_older_waits_for_the_page_in_flight() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..150));
        run.handle(Input::Action(Action::LoadOlder));
        let again = run.handle(Input::Action(Action::LoadOlder));
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn load_older_without_older_is_ignored() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..103));
        let effects = run.handle(Input::Action(Action::LoadOlder));
        assert!(effects.is_empty(), "{effects:?}");
        let none = run.handle(Input::Action(Action::CloseChat));
        assert_eq!(none, [Effect::Emit(Event::Conversation(None))]);
        let more = run.handle(Input::Action(Action::LoadOlder));
        assert!(more.is_empty(), "{more:?}");
    }

    #[test]
    fn stops_when_a_page_adds_nothing() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..150));
        run.handle(Input::Action(Action::LoadOlder));
        let view = conversation(&run.answer(run.tag(1, true), page(100..150))).unwrap();
        assert!(!view.has_older);
        assert!(!view.loading_older);
        assert_eq!(ids(&view).len(), 50);
        let more = run.handle(Input::Action(Action::LoadOlder));
        assert!(more.is_empty(), "{more:?}");
    }

    #[test]
    fn a_failed_older_page_can_be_asked_again() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..150));
        run.handle(Input::Action(Action::LoadOlder));
        let effects = run.refuse(run.tag(1, true));
        let view = conversation(&effects).unwrap();
        assert!(view.has_older && !view.loading_older);
        assert_eq!(
            requests(&run.handle(Input::Action(Action::LoadOlder))).len(),
            1
        );
    }

    #[test]
    fn stale_history_is_dropped() {
        let mut run = ready_run();
        run.handle(open(1));
        run.handle(open(2));
        let stale = run.answer(history_tag(1, false, 1), fixture("history-direct.json"));
        assert!(events(&stale).is_empty(), "{stale:?}");
        let view =
            conversation(&run.answer(run.tag(2, false), fixture("history-group.json"))).unwrap();
        assert_eq!(view.chat_id, 2);
        assert_eq!(ids(&view), [201, 202, 203, 204]);
    }

    #[test]
    fn history_after_close_is_dropped() {
        let mut run = ready_run();
        run.handle(open(1));
        run.handle(Input::Action(Action::CloseChat));
        let late = run.answer(history_tag(1, false, 1), fixture("history-direct.json"));
        assert!(late.is_empty(), "{late:?}");
    }

    #[test]
    fn history_from_an_earlier_opening_of_the_same_chat_is_dropped() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..150));
        run.handle(Input::Action(Action::LoadOlder));
        run.handle(Input::Action(Action::CloseChat));
        let reopened = conversation(&run.handle(open(1))).unwrap();

        // The older page of the first opening, and a first page of it, answer late.
        let stale_older = run.answer(history_tag(1, true, 1), page(52..102));
        assert!(stale_older.is_empty(), "{stale_older:?}");
        let stale_first = run.answer(history_tag(1, false, 1), page(100..110));
        assert!(stale_first.is_empty(), "{stale_first:?}");

        assert_eq!(ids(&reopened), (100..150).collect::<Vec<_>>());
        assert!(reopened.has_older, "the real first page was full");
        assert!(!reopened.loading_older);

        // Also when closed before initial history arrives (uncached), stale gen responses drop.
        run.handle(open(2));
        let gen_a = run.state.opened;
        run.handle(Input::Action(Action::CloseChat));
        run.handle(open(2));
        assert_eq!(run.answer(history_tag(2, false, gen_a), page(1..10)), []);
        let view = conversation(&run.answer(run.tag(2, false), page(100..150))).unwrap();
        assert_eq!(ids(&view), (100..150).collect::<Vec<_>>());
    }

    #[test]
    fn maps_bodies() {
        let mut run = ready_run();
        let direct = opened(&mut run, 1, fixture("history-direct.json"));
        let [first, second, third] = &direct.messages[..] else {
            panic!("{direct:?}");
        };
        assert!(!first.edited && third.edited);
        assert_eq!(first.sender.as_deref(), Some("Alex Example"));
        assert_eq!(second.sender, None);
        assert!(second.from_me);
        assert_eq!(
            first.body,
            Body::Text("Are we still on for lunch?".to_owned())
        );
        assert_eq!(
            first.at,
            "2026-12-09T12:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            second.reactions,
            [ReactionCount {
                kind: "like".to_owned(),
                count: 1,
                mine: false
            }]
        );
        assert_eq!(
            third.attachments,
            [AttachmentView {
                kind: AttachmentKind::Photo,
                name: "IMG_0001.heic".to_owned(),
                bytes: Some(2_048_000),
                preview: PreviewState::None,
            }]
        );
        assert!(third.send_state.is_none());

        let group = opened(&mut run, 2, fixture("history-group.json"));
        let [_, nameless, photo, unsent] = &group.messages[..] else {
            panic!("{group:?}");
        };
        assert_eq!(unsent.body, Body::Unsent);
        // No sender_name: the handle stands in.
        assert_eq!(nameless.sender.as_deref(), Some("+15555550102"));
        assert_eq!(
            photo.reactions,
            [ReactionCount {
                kind: "love".to_owned(),
                count: 1,
                mine: true
            }]
        );
    }

    #[test]
    fn reaction_entries_fold_by_kind_and_reactor() {
        let mut run = ready_run();
        let mut message = row(1, "hi");
        message["reactions"] = json!([
            {"id": 1, "type": "like", "sender": "+15555550101", "is_from_me": false},
            {"id": 2, "type": "like", "sender": "+15555550102", "is_from_me": false},
            {"id": 3, "type": "like", "sender": "+15555550100", "is_from_me": true},
            {"id": 4, "type": "custom", "emoji": "🎉", "sender": "+15555550102", "is_from_me": false},
            {"id": 5, "type": "custom", "sender": "+15555550103", "is_from_me": false},
        ]);
        let view = opened(&mut run, 1, json!({"messages": [message]}));
        assert_eq!(
            view.messages[0].reactions,
            [
                ReactionCount {
                    kind: "like".to_owned(),
                    count: 3,
                    mine: true
                },
                ReactionCount {
                    kind: "🎉".to_owned(),
                    count: 1,
                    mine: false
                },
                ReactionCount {
                    kind: "custom".to_owned(),
                    count: 1,
                    mine: false
                },
            ]
        );
        let entries = &run.state.open.as_ref().unwrap().messages[0].reactions;
        assert_eq!(
            entries[2],
            ReactionEntry {
                kind: "like".to_owned(),
                reactor: "me".to_owned()
            }
        );
        assert_eq!(entries[0].reactor, "+15555550101");
    }

    #[test]
    fn empty_message_gets_a_placeholder() {
        let mut run = ready_run();
        let mut none = row(1, "");
        none.as_object_mut().unwrap().remove("text");
        let mut blank = row(2, " \u{FFFC}\n ");
        blank["attachments"] = json!([]);
        let mut only_file = row(3, "\u{FFFC}");
        only_file["attachments"] =
            json!([{"transfer_name": "notes.pdf", "mime_type": "application/pdf"}]);
        let mut cleaned = row(4, "\u{FFFC}look\u{FFFC}");
        cleaned["attachments"] = json!([]);
        let view = opened(
            &mut run,
            1,
            json!({"messages": [none, blank, only_file, cleaned]}),
        );
        let bodies: Vec<&Body> = view.messages.iter().map(|m| &m.body).collect();
        assert_eq!(
            bodies,
            [
                &Body::Unsupported,
                &Body::Unsupported,
                &Body::Text(String::new()),
                &Body::Text("look".to_owned())
            ]
        );
    }

    #[test]
    fn attachment_kinds() {
        let mut run = ready_run();
        let mut message = row(1, "files");
        message["attachments"] = json!([
            {"transfer_name": "a.pdf", "mime_type": "application/pdf", "total_bytes": 10},
            {"filename": "~/Library/Messages/Attachments/x/b.png", "mime_type": "image/png"},
            {"transfer_name": "gone.heic", "mime_type": "image/heic", "missing": true},
            {},
        ]);
        let view = opened(&mut run, 1, json!({"messages": [message]}));
        let kinds: Vec<(AttachmentKind, &str, Option<u64>)> = view.messages[0]
            .attachments
            .iter()
            .map(|a| (a.kind, a.name.as_str(), a.bytes))
            .collect();
        assert_eq!(
            kinds,
            [
                (AttachmentKind::File, "a.pdf", Some(10)),
                (AttachmentKind::Photo, "b.png", None),
                (AttachmentKind::Missing, "gone.heic", None),
                (AttachmentKind::File, "attachment", None),
            ]
        );
    }

    #[test]
    fn reply_quotes_loaded_target() {
        let mut run = ready_run();
        let long = "x".repeat(80);
        let mut quoting = row(2, "answer");
        quoting["reply_to_guid"] = json!("M1");
        let mut missing = row(3, "answer");
        missing["reply_to_guid"] = json!("M404");
        let view = opened(
            &mut run,
            1,
            json!({"messages": [row(1, &long), quoting, missing]}),
        );
        assert_eq!(view.messages[0].reply, None);
        assert_eq!(
            view.messages[1].reply,
            Some(ReplyView::Quote("x".repeat(60)))
        );
        assert_eq!(view.messages[2].reply, Some(ReplyView::Unknown));
    }

    #[test]
    fn a_reply_to_an_unsent_or_empty_message_is_not_quoted() {
        let mut run = ready_run();
        let mut unsent = row(1, "withdrawn words");
        unsent["unsent_at"] = json!(at(1));
        let mut attachment_only = row(2, "\u{FFFC}");
        attachment_only["attachments"] =
            json!([{"transfer_name": "notes.pdf", "mime_type": "application/pdf"}]);
        let text = row(3, "plain words");
        let mut replies = Vec::new();
        for (id, guid) in [(4, "M1"), (5, "M2"), (6, "M3")] {
            let mut reply = row(id, "answer");
            reply["reply_to_guid"] = json!(guid);
            replies.push(reply);
        }
        let mut messages = vec![unsent, attachment_only, text];
        messages.extend(replies);
        let view = opened(&mut run, 1, json!({ "messages": messages }));
        assert_eq!(view.messages[3].reply, Some(ReplyView::Unknown));
        assert_eq!(view.messages[4].reply, Some(ReplyView::Unknown));
        assert_eq!(
            view.messages[5].reply,
            Some(ReplyView::Quote("plain words".to_owned()))
        );
    }

    #[test]
    fn thread_metadata_groups_direct_chained_and_missing_root_replies() {
        let mut run = ready_run();
        let m1 = row(1, "root message");
        let mut m2 = row(2, "direct reply");
        m2["reply_to_guid"] = json!("M1");
        let mut m3 = row(3, "chained reply");
        m3["reply_to_guid"] = json!("M2");
        let mut m4 = row(4, "reply to missing one");
        m4["reply_to_guid"] = json!("M404");
        let mut m5 = row(5, "reply to missing two");
        m5["reply_to_guid"] = json!("M404");
        let mut m6 = row(6, "reply to other missing");
        m6["reply_to_guid"] = json!("M405");
        let m7 = row(7, "standalone message");

        let view = opened(
            &mut run,
            1,
            json!({ "messages": [m1, m2, m3, m4, m5, m6, m7] }),
        );

        assert_eq!(view.messages[0].thread_id.as_deref(), Some("M1"));
        assert_eq!(view.messages[0].thread_reply_count, 2);
        assert_eq!(view.messages[0].reply, None);

        assert_eq!(view.messages[1].thread_id.as_deref(), Some("M1"));
        assert_eq!(view.messages[1].thread_reply_count, 2);
        assert_eq!(
            view.messages[1].reply,
            Some(ReplyView::Quote("root message".to_owned()))
        );

        assert_eq!(view.messages[2].thread_id.as_deref(), Some("M1"));
        assert_eq!(view.messages[2].thread_reply_count, 2);
        assert_eq!(
            view.messages[2].reply,
            Some(ReplyView::Quote("direct reply".to_owned()))
        );

        assert_eq!(view.messages[3].thread_id.as_deref(), Some("M404"));
        assert_eq!(view.messages[3].thread_reply_count, 2);
        assert_eq!(view.messages[3].reply, Some(ReplyView::Unknown));

        assert_eq!(view.messages[4].thread_id.as_deref(), Some("M404"));
        assert_eq!(view.messages[4].thread_reply_count, 2);
        assert_eq!(view.messages[4].reply, Some(ReplyView::Unknown));

        assert_eq!(view.messages[5].thread_id.as_deref(), Some("M405"));
        assert_eq!(view.messages[5].thread_reply_count, 1);
        assert_eq!(view.messages[5].reply, Some(ReplyView::Unknown));

        assert_eq!(view.messages[6].thread_id, None);
        assert_eq!(view.messages[6].thread_reply_count, 0);
    }

    #[test]
    fn thread_metadata_excludes_unsent_replies_and_preserves_unsent_or_attachment_parents() {
        let mut run = ready_run();
        let mut m1 = row(1, "withdrawn parent");
        m1["unsent_at"] = json!(at(1));
        let mut m2 = row(2, "reply to unsent parent");
        m2["reply_to_guid"] = json!("M1");
        let mut m3 = row(3, "withdrawn reply");
        m3["unsent_at"] = json!(at(3));
        m3["reply_to_guid"] = json!("M1");
        let mut m4 = row(4, "\u{FFFC}");
        m4["attachments"] = json!([{"transfer_name": "photo.jpg", "mime_type": "image/jpeg"}]);
        let mut m5 = row(5, "reply to photo");
        m5["reply_to_guid"] = json!("M4");

        let view = opened(&mut run, 1, json!({ "messages": [m1, m2, m3, m4, m5] }));

        assert_eq!(view.messages[0].thread_id.as_deref(), Some("M1"));
        assert_eq!(view.messages[0].thread_reply_count, 1);
        assert_eq!(view.messages[0].body, Body::Unsent);

        assert_eq!(view.messages[1].thread_id.as_deref(), Some("M1"));
        assert_eq!(view.messages[1].thread_reply_count, 1);
        assert_eq!(view.messages[1].reply, Some(ReplyView::Unknown));

        assert_eq!(view.messages[2].thread_id, None);
        assert_eq!(view.messages[2].thread_reply_count, 0);
        assert_eq!(view.messages[2].reply, None);
        assert_eq!(view.messages[2].body, Body::Unsent);

        assert_eq!(view.messages[3].thread_id.as_deref(), Some("M4"));
        assert_eq!(view.messages[3].thread_reply_count, 1);

        assert_eq!(view.messages[4].thread_id.as_deref(), Some("M4"));
        assert_eq!(view.messages[4].thread_reply_count, 1);
        assert_eq!(view.messages[4].reply, Some(ReplyView::Unknown));
    }

    #[test]
    fn thread_metadata_breaks_reply_cycles_safely() {
        let mut run_a = ready_run();
        let mut run_b = ready_run();
        let mut m1 = row(1, "cycle one");
        m1["reply_to_guid"] = json!("M2");
        let mut m2 = row(2, "cycle two");
        m2["reply_to_guid"] = json!("M1");
        let mut m3 = row(3, "self cycle");
        m3["reply_to_guid"] = json!("M3");

        let view_a = opened(
            &mut run_a,
            1,
            json!({ "messages": [m1.clone(), m2.clone(), m3.clone()] }),
        );
        let view_b = opened(&mut run_b, 1, json!({ "messages": [m1, m2, m3] }));

        assert_eq!(view_a.messages.len(), 3);
        for (a, b) in view_a.messages.iter().zip(view_b.messages.iter()) {
            assert!(a.thread_id.is_some());
            assert!(a.thread_reply_count >= 1);
            assert_eq!(a.thread_id, b.thread_id);
            assert_eq!(a.thread_reply_count, b.thread_reply_count);
        }
        assert_eq!(view_a.messages[2].thread_id.as_deref(), Some("M3"));
        assert_eq!(view_a.messages[2].thread_reply_count, 1);
    }

    #[test]
    fn history_names_fill_group_titles() {
        let mut run = ready_run();
        // Chat 3 is an unnamed group of +15555550102 and +15555550103.
        run.handle(open(3));
        let mut named = row(1, "hi");
        named["chat_id"] = json!(3);
        named["sender"] = json!("+15555550103");
        named["sender_name"] = json!("Casey Example");
        let mut blank = row(2, "hi");
        blank["sender"] = json!("+15555550102");
        blank["sender_name"] = json!("");
        let effects = run.answer(run.tag(3, false), json!({"messages": [named, blank]}));
        let emitted = events(&effects);
        let list = emitted.iter().find_map(|event| match event {
            Event::Chats(views) => Some(views),
            _ => None,
        });
        let list = list.expect("chat list not re-sent");
        let title = &list.iter().find(|v| v.id == 3).unwrap().title;
        assert_eq!(title, "+15555550102, Casey Example");
        assert_eq!(conversation(&effects).unwrap().title, *title);
    }

    #[test]
    fn can_send_follows_the_link_and_read_only() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        run.answer(run.list_tag(), chats());
        run.handle(open(1));
        let early = conversation(&run.answer(run.tag(1, false), page(1..3))).unwrap();
        assert!(!early.can_send, "not connected yet");
        let connected = run.answer(Tag::Subscribe, json!({"subscription": 1}));
        assert!(conversation(&connected).unwrap().can_send);
        let lost = run.handle(ended());
        assert!(!conversation(&lost).unwrap().can_send);

        let mut read_only = ready_run();
        read_only.state.read_only = true;
        let view = opened(&mut read_only, 1, page(1..3));
        assert!(!view.can_send);
    }

    #[test]
    fn unchanged_conversation_is_not_sent_again() {
        let mut run = ready_run();
        opened(&mut run, 1, page(1..3));
        let again = run.answer(run.list_tag(), chats());
        assert!(events(&again).is_empty(), "{again:?}");
        let ticks = run.ticks_until(secs(5));
        assert!(ticks.is_empty(), "{ticks:?}");
    }

    #[test]
    fn one_bad_row_does_not_fail_the_page() {
        let mut run = ready_run();
        let view = opened(
            &mut run,
            1,
            json!({"messages": [row(1, "a"), {"id": "x"}, row(3, "c")]}),
        );
        assert_eq!(ids(&view), [1, 3]);
    }

    #[test]
    fn contacts_ready_reloads_open_chat() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats());
        run.handle(open(1));
        run.answer(run.tag(1, false), page(1..3));
        run.tick_at(secs(2));
        let effects = run.answer(CONTACTS, ready());
        assert_eq!(
            requests(&effects),
            [
                ("chats.list", Some(list_params())),
                (
                    "messages.history",
                    Some(json!({"chat_id": 1, "limit": 50, "attachments": true}))
                )
            ]
        );
        // The reload merges: nothing is duplicated and names update in place.
        let mut renamed = row(1, "hello");
        renamed["sender_name"] = json!("Alex Example");
        let view = conversation(&run.answer(
            run.tag(1, false),
            json!({"messages": [renamed, row(2, "hello")]}),
        ))
        .unwrap();
        assert_eq!(ids(&view), [1, 2]);
        assert_eq!(view.messages[0].sender.as_deref(), Some("Alex Example"));
        assert!(!view.has_older);
    }

    #[test]
    fn contacts_ready_without_an_open_chat_asks_only_for_the_list() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats());
        run.tick_at(secs(2));
        let effects = run.answer(CONTACTS, ready());
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
    }

    fn notify(envelope: &Value) -> Input {
        let params = &envelope["params"];
        let method = envelope["method"].as_str().unwrap();
        Input::Link(LinkEvent::Notification(parse_notification(method, params)))
    }

    /// A `message` notification around one row.
    fn live(message: impl Into<Value>) -> Input {
        let message: Value = message.into();
        notify(&json!({"method": "message", "params": {"subscription": 1, "message": message}}))
    }

    /// A new incoming unread row of `chat_id`.
    fn incoming(chat_id: i64, id: i64, created_at: &str) -> Value {
        json!({
            "id": id, "chat_id": chat_id, "guid": format!("L{id}"), "sender": "+15555550101",
            "is_from_me": false, "is_read": false, "text": "synthetic", "created_at": created_at,
        })
    }

    fn at_time(time: &str) -> Timestamp {
        time.parse().unwrap()
    }

    /// The last chat list among the events, if any.
    fn chat_list(effects: &[Effect]) -> Option<Vec<ChatView>> {
        events(effects)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                Event::Chats(list) => Some(list.clone()),
                _ => None,
            })
    }

    fn list_ids(list: &[ChatView]) -> Vec<i64> {
        list.iter().map(|chat| chat.id).collect()
    }

    /// Chat 1 open on its history, with the answered chat list.
    fn direct_open() -> Run {
        let mut run = ready_run();
        opened(&mut run, 1, fixture("history-direct.json"));
        run
    }

    fn liked_count(view: &ConversationView, message: usize) -> u32 {
        view.messages[message]
            .reactions
            .iter()
            .find(|count| count.kind == "like")
            .map_or(0, |count| u32::try_from(count.count).unwrap())
    }

    #[test]
    fn new_row_appends_to_open_chat() {
        let mut run = direct_open();
        let effects = run.handle(notify(&fixture("notify-new.json")));
        let view = conversation(&effects).expect("no conversation");
        assert_eq!(ids(&view), [101, 102, 103, 301]);
        assert_eq!(view.messages[3].body, Body::Text("Running late".to_owned()));
        assert_eq!(run.state.watch_rowid, Some(301));
    }

    #[test]
    fn new_row_moves_chat_to_top() {
        let mut run = ready_run();
        let effects = run.handle(live(incoming(2, 400, "2026-12-09T13:00:00.000Z")));
        let list = chat_list(&effects).expect("no chat list");
        assert_eq!(list_ids(&list), [2, 1, 3, 4]);
        assert_eq!(
            list[0].last_message_at,
            Some(at_time("2026-12-09T13:00:00Z"))
        );
        assert!(list[0].unread, "an incoming unread row in a closed chat");
        assert_eq!(run.state.watch_rowid, Some(400));
    }

    #[test]
    fn read_or_own_rows_do_not_add_unread() {
        let mut run = ready_run();
        let mut mine = incoming(2, 400, "2026-12-09T13:00:00.000Z");
        mine["is_from_me"] = json!(true);
        let list = chat_list(&run.handle(live(mine))).expect("no chat list");
        assert!(!list[0].unread);
        let mut read = incoming(2, 401, "2026-12-09T13:01:00.000Z");
        read["is_read"] = json!(true);
        let list = chat_list(&run.handle(live(read))).expect("no chat list");
        assert!(!list[0].unread);
    }

    #[test]
    fn rows_of_the_open_chat_are_not_unread() {
        let mut run = ready_run();
        run.handle(open(2));
        let effects = run.handle(live(incoming(2, 400, "2026-12-09T13:00:00.000Z")));
        let list = chat_list(&effects).expect("no chat list");
        assert!(!list[0].unread);
        assert_eq!(list_ids(&list), [2, 1, 3, 4]);
    }

    #[test]
    fn a_late_row_does_not_move_its_chat_down() {
        let mut run = ready_run();
        run.handle(live(incoming(1, 400, "2026-12-09T12:00:00.000Z")));
        let first = &run.state.chats[0];
        assert_eq!(first.id, 1);
        assert_eq!(first.last_message_at, Some(at_time("2026-12-09T12:30:00Z")));
    }

    #[test]
    fn duplicate_notification_is_ignored() {
        let mut run = direct_open();
        run.handle(notify(&fixture("notify-new.json")));
        let effects = run.handle(notify(&fixture("notify-new.json")));
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(run.state.watch_rowid, Some(301));
    }

    #[test]
    fn edit_replaces_in_place() {
        let mut run = direct_open();
        run.handle(notify(&fixture("notify-new.json")));
        let effects = run.handle(notify(&fixture("notify-edited.json")));
        let view = conversation(&effects).expect("no conversation");
        assert_eq!(ids(&view), [101, 102, 103, 301]);
        assert_eq!(
            view.messages[3].body,
            Body::Text("Running a bit late".to_owned())
        );
        assert!(view.messages[3].edited);
    }

    #[test]
    fn edit_keeps_reactions_the_live_row_leaves_out() {
        let mut run = direct_open();
        let mut edited = incoming(1, 102, "2026-12-09T12:05:00.000Z");
        edited["guid"] = json!("MSG-0002");
        edited["type"] = json!("edited");
        edited["text"] = json!("Yes, 12:15 works.");
        let view = conversation(&run.handle(live(edited))).expect("no conversation");
        assert_eq!(liked_count(&view, 1), 1);
    }

    #[test]
    fn unsend_blanks_and_keeps_position() {
        let mut run = direct_open();
        run.handle(notify(&fixture("notify-new.json")));
        run.handle(live(incoming(1, 302, "2026-12-09T13:10:00.000Z")));
        let effects = run.handle(notify(&fixture("notify-unsent.json")));
        let view = conversation(&effects).expect("no conversation");
        assert_eq!(ids(&view), [101, 102, 103, 301, 302]);
        assert_eq!(view.messages[3].body, Body::Unsent);
    }

    #[test]
    fn unsend_drops_the_messages_attachments() {
        let mut run = ready_run();
        let mut photo = incoming(1, 301, "2026-12-09T13:00:00.000Z");
        photo["guid"] = json!("MSG-0201");
        photo["attachments"] =
            json!([{"transfer_name": "IMG_0002.heic", "mime_type": "image/heic"}]);
        opened(&mut run, 1, json!({"messages": [photo]}));
        let view = conversation(&run.handle(notify(&fixture("notify-unsent.json"))))
            .expect("no conversation");
        assert_eq!(view.messages[0].body, Body::Unsent);
        assert_eq!(view.messages[0].attachments.len(), 0);
    }

    #[test]
    fn mutations_do_not_move_cursor() {
        let mut run = direct_open();
        run.handle(live(incoming(1, 500, "2026-12-09T13:00:00.000Z")));
        run.handle(live(incoming(1, 301, "2026-12-09T12:59:00.000Z")));
        let before = run.state.chats.clone();
        run.handle(notify(&fixture("notify-edited.json")));
        run.handle(notify(&fixture("notify-unsent.json")));
        assert_eq!(run.state.watch_rowid, Some(500));
        assert_eq!(run.state.chats, before);
    }

    #[test]
    fn mutation_of_a_row_not_loaded_is_ignored() {
        let mut run = direct_open();
        let effects = run.handle(notify(&fixture("notify-edited.json")));
        assert!(effects.is_empty(), "{effects:?}");
    }

    #[test]
    fn reaction_add_and_remove() {
        let mut run = direct_open();
        let reaction = fixture("notify-reaction.json");
        // The history already holds this reactor's like.
        let mut remove = reaction.clone();
        remove["params"]["message"]["is_reaction_add"] = json!(false);
        let view = conversation(&run.handle(notify(&remove))).expect("no conversation");
        assert_eq!(liked_count(&view, 1), 0);

        let view = conversation(&run.handle(notify(&reaction))).expect("no conversation");
        assert_eq!(liked_count(&view, 1), 1);
        assert_eq!(
            ids(&view),
            [101, 102, 103],
            "a reaction row is never appended"
        );

        // The same reactor and kind again adds nothing; a removal that finds none does nothing.
        let mut again = reaction.clone();
        again["params"]["message"]["id"] = json!(303);
        let effects = run.handle(notify(&again));
        assert!(conversation(&effects).is_none());
        remove["params"]["message"]["id"] = json!(304);
        run.handle(notify(&remove));
        let effects = run.handle(notify(&remove));
        assert!(conversation(&effects).is_none());
        assert_eq!(run.state.watch_rowid, Some(304));
    }

    #[test]
    fn reaction_row_moves_the_chat_and_the_cursor() {
        let mut run = direct_open();
        let effects = run.handle(notify(&fixture("notify-reaction.json")));
        let list = chat_list(&effects).expect("no chat list");
        assert_eq!(
            list[0].last_message_at,
            Some(at_time("2026-12-09T13:05:00Z"))
        );
        assert_eq!(run.state.watch_rowid, Some(302));
    }

    #[test]
    fn reaction_kind_and_reactor_rules() {
        let mut run = direct_open();
        let mut mine = fixture("notify-reaction.json");
        {
            let row = &mut mine["params"]["message"];
            row["is_from_me"] = json!(true);
            row["reaction_type"] = json!("emoji");
            row["reaction_emoji"] = json!("\u{1F389}");
        }
        let view = conversation(&run.handle(notify(&mine))).expect("no conversation");
        let party = view.messages[1]
            .reactions
            .iter()
            .find(|count| count.kind == "\u{1F389}")
            .expect("no emoji reaction");
        assert!(party.mine);

        let mut bare = fixture("notify-reaction.json");
        bare["params"]["message"]["id"] = json!(310);
        bare["params"]["message"]["reaction_type"] = json!("custom");
        let view = conversation(&run.handle(notify(&bare))).expect("no conversation");
        assert!(
            view.messages[1]
                .reactions
                .iter()
                .any(|count| count.kind == "custom")
        );
    }

    #[test]
    fn live_rows_feed_the_names_map() {
        let mut run = ready_run();
        let mut row = incoming(3, 400, "2026-12-09T13:00:00.000Z");
        row["sender"] = json!("+15555550103");
        row["sender_name"] = json!("Casey Example");
        let list = chat_list(&run.handle(live(row))).expect("no chat list");
        let title = &list.iter().find(|chat| chat.id == 3).unwrap().title;
        assert_eq!(title, "+15555550102, Casey Example");
    }

    #[test]
    fn unknown_chat_is_fetched() {
        let mut run = ready_run();
        let effects = run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        assert_eq!(
            requests(&effects),
            [("chats.get", Some(json!({"chat_id": 9})))]
        );
        assert_eq!(tags(&effects), [run.get_tag(9)]);

        // One request while it is pending; the rows are held.
        let mut read = incoming(9, 401, "2026-12-09T13:02:00.000Z");
        read["is_read"] = json!(true);
        let effects = run.handle(live(read));
        assert!(effects.is_empty(), "{effects:?}");
        let mut mine = incoming(9, 402, "2026-12-09T13:01:00.000Z");
        mine["is_from_me"] = json!(true);
        let effects = run.handle(live(mine));
        assert!(effects.is_empty(), "{effects:?}");

        let reply = fixture("chats-get.json");
        let list = chat_list(&run.answer(run.get_tag(9), reply)).expect("no chat list");
        assert_eq!(list_ids(&list), [9, 1, 2, 3, 4]);
        assert_eq!(
            list[0].last_message_at,
            Some(at_time("2026-12-09T13:02:00Z"))
        );
        assert!(list[0].unread, "one held row was incoming and unread");
        assert_eq!(list[0].title, "Brunch crew");
    }

    #[test]
    fn held_unread_rows_are_counted() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        run.handle(live(incoming(9, 401, "2026-12-09T13:01:00.000Z")));
        let reply = json!({
            "id": 9, "identifier": "+15555550104", "guid": "G9", "is_group": false,
        });
        run.answer(run.get_tag(9), reply);
        let chat = run.state.chats.iter().find(|chat| chat.id == 9).unwrap();
        assert_eq!(chat.unread_count, Some(2));
    }

    #[test]
    fn failed_fetch_drops_the_held_rows() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        let effects = run.refuse(run.get_tag(9));
        assert!(chat_list(&effects).is_none());
        assert!(run.state.held.is_empty());
        // The next row for it asks again.
        let effects = run.handle(live(incoming(9, 401, "2026-12-09T13:01:00.000Z")));
        assert_eq!(tags(&effects), [run.get_tag(9)]);
    }

    #[test]
    fn fetched_chat_already_listed_is_not_inserted_twice() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        run.tick_at(secs(60));
        let listed = json!({"chats": [{"id": 9, "identifier": "x", "guid": "G9"}]});
        run.answer(run.list_tag(), listed);
        let reply = json!({"id": 9, "identifier": "x", "guid": "G9"});
        run.answer(run.get_tag(9), reply);
        assert_eq!(run.state.chats.len(), 1);
    }

    #[test]
    fn unknown_chat_without_chats_get_lists_once() {
        let mut status = ready();
        status["methods"] = json!([
            "status",
            "watch.subscribe",
            "chats.list",
            "messages.history",
            "send"
        ]);
        let mut run = Run::new();
        run.connect(status);
        run.answer(run.list_tag(), chats());

        let effects = run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
        // The list is already out for the first.
        let effects = run.handle(live(incoming(10, 401, "2026-12-09T13:01:00.000Z")));
        assert!(requests(&effects).is_empty(), "{effects:?}");

        // Its answer brings the chats, so nothing is held after it.
        run.answer(run.list_tag(), chats());
        assert!(run.state.held.is_empty());
    }

    #[test]
    fn overflow_resubscribes_from_cursor() {
        let mut run = direct_open();
        run.handle(notify(&fixture("notify-new.json")));

        // The rowid imsg names wins, and the open chat's newest page is loaded again.
        let effects = run.handle(notify(&fixture("notify-overflow.json")));
        assert_eq!(
            requests(&effects),
            [
                (
                    "watch.subscribe",
                    Some(
                        json!({"attachments": true, "include_reactions": true, "since_rowid": 9000})
                    )
                ),
                (
                    "messages.history",
                    Some(json!({"chat_id": 1, "limit": 50, "attachments": true}))
                ),
            ]
        );
        assert_eq!(tags(&effects), [Tag::Subscribe, run.tag(1, false)]);

        // Without it, the newest row seen.
        let bare = json!({"method": "watch.overflow", "params": {"subscription": 1}});
        let effects = run.handle(notify(&bare));
        assert_eq!(
            requests(&effects)[0],
            (
                "watch.subscribe",
                Some(json!({"attachments": true, "include_reactions": true, "since_rowid": 301}))
            )
        );
    }

    #[test]
    fn overflow_before_any_row_subscribes_at_the_tail() {
        let mut run = ready_run();
        let bare = json!({"method": "watch.overflow", "params": {"subscription": 1}});
        let effects = run.handle(notify(&bare));
        assert_eq!(
            requests(&effects),
            [("watch.subscribe", Some(subscribe_params()))]
        );
    }

    #[test]
    fn failed_resubscribe_restarts_the_link() {
        let mut run = ready_run();
        run.handle(notify(&fixture("notify-overflow.json")));
        assert_eq!(
            run.refuse(Tag::Subscribe),
            [Effect::StopLink, reconnecting()]
        );
    }

    #[test]
    fn reconnect_reloads_open_chat() {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..103));
        run.handle(ended());
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);
        let effects = link_up(&mut run);
        assert_eq!(effects[0], Effect::Emit(Event::Link(LinkState::Connected)));
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({"chat_id": 1, "limit": 50, "attachments": true}))
            )]
        );
        assert_eq!(tags(&effects), [run.tag(1, false)]);

        // The cursor does not replay an edit made while the link was down; the page shows it.
        let mut newest = page(100..103);
        newest["messages"][2]["text"] = json!("hello again");
        newest["messages"][2]["edited_at"] = json!(at(103));
        let view = conversation(&run.answer(run.tag(1, false), newest)).unwrap();
        assert_eq!(ids(&view), [100, 101, 102]);
        assert_eq!(view.messages[2].body, Body::Text("hello again".to_owned()));
        assert!(view.messages[2].edited);
    }

    fn database_unavailable() -> RpcError {
        rpc_error(-32002)
    }

    fn database_notice() -> Effect {
        Effect::Emit(Event::Notice(Notice::DatabaseUnavailable))
    }

    #[test]
    fn database_unavailable_retries_request() {
        let mut run = Run::new();
        run.connect(ready());
        // The link stays: the same imsg answers once the database can be read.
        assert_eq!(
            run.answer_error(run.list_tag(), database_unavailable()),
            [database_notice()]
        );
        let early = run.tick_at(Duration::from_millis(500));
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(
            requests(&run.tick_at(secs(1))),
            [("chats.list", Some(list_params()))]
        );

        // Told once while it lasts, and each retry waits twice as long.
        let again = run.answer_error(run.list_tag(), database_unavailable());
        assert!(again.is_empty(), "{again:?}");
        let early = run.ticks_until(secs(2));
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(tags(&run.tick_at(secs(3))), [run.list_tag()]);

        // A success ends it, so the next failure is told again and waits the least. A history
        // page is asked for again the same way.
        run.answer(run.list_tag(), chats());
        run.handle(open(1));
        assert_eq!(
            run.answer_error(run.tag(1, false), database_unavailable()),
            [database_notice()]
        );
        assert_eq!(tags(&run.tick_at(secs(4))), [run.tag(1, false)]);
    }

    #[test]
    fn database_retries_end_with_the_opening_or_the_link() {
        let mut run = ready_run();
        run.handle(open(1));
        run.answer_error(run.tag(1, false), database_unavailable());
        // The window left the chat before the retry was due.
        run.handle(open(2));
        let quiet = run.ticks_until(secs(5));
        assert!(quiet.is_empty(), "{quiet:?}");

        let view = opened(&mut run, 1, page(100..150));
        assert!(view.has_older);
        run.handle(Input::Action(Action::LoadOlder));
        run.answer_error(run.tag(1, true), database_unavailable());
        // The page is still coming, so asking again adds nothing.
        let waiting = run.handle(Input::Action(Action::LoadOlder));
        assert!(waiting.is_empty(), "{waiting:?}");
        // The next link lists and reloads anyway, so a retry due on the lost one is dropped.
        run.handle(ended());
        assert_eq!(run.tick_at(secs(6)), [Effect::StartLink]);
    }

    /// A startup status from an imsg that cannot read the database: it lists none of the reads.
    fn database_down() -> Value {
        json!({
            "version": "0.21.2",
            "database": {"ready": false},
            "methods": ["status", "send"],
        })
    }

    #[test]
    fn a_startup_status_without_the_database_asks_again() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        // The reads it leaves out come back with the database, so their absence is no verdict.
        assert_eq!(run.answer(STARTUP, database_down()), [database_notice()]);
        let early = run.tick_at(Duration::from_millis(500));
        assert!(early.is_empty(), "{early:?}");
        // On the same link: the same imsg answers once it can read the database.
        assert_eq!(run.tick_at(secs(1)), [request("status", None, STARTUP)]);

        // Told once while it lasts, and each retry waits twice as long.
        let again = run.answer(STARTUP, database_down());
        assert!(again.is_empty(), "{again:?}");
        let early = run.ticks_until(secs(2));
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(tags(&run.tick_at(secs(3))), [STARTUP]);

        assert_eq!(
            requests(&run.answer(STARTUP, ready())),
            [
                ("watch.subscribe", Some(subscribe_params())),
                ("chats.list", Some(list_params()))
            ]
        );
        assert_eq!(
            run.answer(Tag::Subscribe, json!({"subscription": 1})),
            [Effect::Emit(Event::Link(LinkState::Connected))]
        );
    }

    #[test]
    fn a_status_without_a_database_block_still_needs_every_method() {
        // An older imsg may not report the database at all; it is taken as ready, so a method
        // that imsg lacks still fails the link.
        let mut status = ready();
        status.as_object_mut().unwrap().remove("database");
        status["methods"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m != "chats.list");
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        assert_eq!(
            run.answer(STARTUP, status),
            [
                failed(FailReason::MissingMethod("chats.list".to_owned())),
                Effect::StopLink
            ]
        );
    }

    #[test]
    fn each_link_tells_of_an_unreadable_database_afresh() {
        let mut run = Run::new();
        run.connect(ready());
        assert_eq!(
            run.answer_error(run.list_tag(), database_unavailable()),
            [database_notice()]
        );
        assert_eq!(tags(&run.tick_at(secs(1))), [run.list_tag()]);
        let again = run.answer_error(run.list_tag(), database_unavailable());
        assert!(again.is_empty(), "{again:?}");

        // The link drops before the database is back. A window may take a connected link as a
        // fresh start, so the new link tells it again, and its retries wait the least again.
        run.handle(ended());
        assert_eq!(run.ticks_until(secs(2)), [Effect::StartLink]);
        link_up(&mut run);
        assert_eq!(
            run.answer_error(run.list_tag(), database_unavailable()),
            [database_notice()]
        );
        assert_eq!(tags(&run.tick_at(secs(3))), [run.list_tag()]);

        // The same for a startup status that finds the database down.
        run.handle(ended());
        assert_eq!(run.ticks_until(secs(5)), [Effect::StartLink]);
        run.handle(Input::LinkStarted);
        assert_eq!(run.answer(STARTUP, database_down()), [database_notice()]);
    }

    #[test]
    fn a_streak_begun_before_the_link_connects_ends_with_the_connection() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        // imsg answers out of order: the list's refusal comes before the subscription's answer.
        assert_eq!(
            run.answer_error(run.list_tag(), database_unavailable()),
            [database_notice()]
        );
        assert_eq!(
            run.answer(Tag::Subscribe, json!({"subscription": 1})),
            [Effect::Emit(Event::Link(LinkState::Connected))]
        );
        // A window clears the notice when the link connects, so the next refusal tells it again.
        assert_eq!(tags(&run.tick_at(secs(1))), [run.list_tag()]);
        assert_eq!(
            run.answer_error(run.list_tag(), database_unavailable()),
            [database_notice()]
        );
    }

    #[test]
    fn database_unavailable_on_subscribe_restarts_the_link() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        assert_eq!(
            run.answer_error(Tag::Subscribe, database_unavailable()),
            [database_notice(), Effect::StopLink, reconnecting()]
        );
    }

    #[test]
    fn a_contacts_poll_answered_after_giving_up_is_taken() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats());
        assert_eq!(tags(&run.ticks_until(secs(2))), [CONTACTS]);
        // The poll is still out when the minute ends.
        let gave_up = run.ticks_until(secs(60));
        assert!(
            events(&gave_up).contains(&&Event::Notice(Notice::ContactsUnavailable)),
            "{gave_up:?}"
        );
        assert_eq!(
            requests(&run.answer(CONTACTS, ready())),
            [("chats.list", Some(list_params()))]
        );
    }

    #[test]
    fn unread_needs_mac_unread_and_newer_than_seen() {
        let seen = Some(at_time("2026-12-09T12:00:00Z"));
        let before = Some(at_time("2026-12-09T11:00:00Z"));
        let after = Some(at_time("2026-12-09T13:00:00Z"));
        // The Mac's unread count is the first condition, checked by the callers' views; this is
        // the second: newer than seen, in all four combinations with a count.
        assert!(unseen(after, None), "never seen");
        assert!(unseen(after, seen), "newer than seen");
        assert!(!unseen(before, seen), "older than seen");
        assert!(!unseen(seen, seen), "exactly seen");
        assert!(unseen(None, None), "no time, never seen");
        assert!(!unseen(None, seen), "no time, seen once");

        let mut known = SeenMap::default();
        known.record("iMessage;-;+15555550101", at_time("2026-12-09T12:30:00Z"));
        let mut run = Run::new();
        run.state.seen = known;
        run.connect(ready());
        let list = chat_list(&run.answer(run.list_tag(), chats())).expect("no chat list");
        // Chat 1 has unread messages, but none newer than what was seen.
        assert!(!list[0].unread);
        let mut newer = SeenMap::default();
        newer.record("iMessage;-;+15555550101", at_time("2026-12-09T12:00:00Z"));
        let effects = run.handle(Input::SeenChanged(newer));
        assert!(events(&effects).is_empty(), "an older time changes nothing");
    }

    #[test]
    fn seen_clears_dot_and_writes() {
        let mut run = ready_run();
        let effects = run.handle(Input::Action(Action::Seen { chat_id: 1 }));
        let list = chat_list(&effects).expect("no chat list");
        assert!(!list[0].unread);
        let written: Vec<&SeenMap> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::WriteSeen(map) => Some(map),
                _ => None,
            })
            .collect();
        assert_eq!(written.len(), 1, "{effects:?}");
        assert_eq!(
            written[0].get("iMessage;-;+15555550101"),
            Some(at_time("2026-12-09T12:30:00Z"))
        );

        let again = run.handle(Input::Action(Action::Seen { chat_id: 1 }));
        assert!(again.is_empty(), "nothing changed: {again:?}");
        let unknown = run.handle(Input::Action(Action::Seen { chat_id: 99 }));
        assert!(unknown.is_empty(), "{unknown:?}");

        // A newer message brings the dot back.
        let live = run.handle(live(incoming(1, 400, "2026-12-09T13:00:00.000Z")));
        let list = chat_list(&live).expect("no chat list");
        assert!(list[0].unread);
    }

    #[test]
    fn seen_changed_merges_and_clears_the_dot() {
        let mut run = ready_run();
        let mut other = SeenMap::default();
        other.record("iMessage;-;+15555550101", at_time("2026-12-09T12:30:00Z"));
        let effects = run.handle(Input::SeenChanged(other.clone()));
        assert!(!chat_list(&effects).expect("no chat list")[0].unread);
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::WriteSeen(_))),
            "the file is already up to date"
        );
        let again = run.handle(Input::SeenChanged(other));
        assert!(again.is_empty(), "{again:?}");
    }

    fn say(text: &str) -> Input {
        Input::Action(Action::SendText {
            text: text.to_owned(),
        })
    }

    fn send_tag(local: u64) -> Tag {
        Tag::Send { local }
    }

    /// How many `send` requests the effects make.
    fn sends(effects: &[Effect]) -> usize {
        requests(effects)
            .iter()
            .filter(|(method, _)| *method == "send")
            .count()
    }

    /// Each local row of a conversation, by its id, with how its send is going.
    fn local_rows(view: &ConversationView) -> Vec<(u64, SendState)> {
        view.messages
            .iter()
            .filter_map(|m| match (m.key, m.send_state) {
                (MessageKey::Local(local), Some(state)) => Some((local, state)),
                _ => None,
            })
            .collect()
    }

    /// A new row the user sent in chat 1, as the watch feed carries it.
    fn own_row(id: i64, text: &str) -> Value {
        json!({
            "id": id, "chat_id": 1, "guid": format!("S{id}"), "sender": "+15555550100",
            "is_from_me": true, "text": text, "created_at": at(id),
        })
    }

    /// A delivery failure as imsg reports one.
    fn delivery_error(code: i64, retry_safe: bool, disposition: &str) -> RpcError {
        RpcError {
            code,
            message: "synthetic delivery failure".to_owned(),
            data: Some(json!({
                "retry_safe": retry_safe, "disposition": disposition,
                "transport": "applescript", "operation": "send", "detail": "synthetic",
            })),
        }
    }

    fn maybe_sent() -> RpcError {
        serde_json::from_value(fixture("error-maybe-sent.json")).unwrap()
    }

    /// Chat 1 open on rows 100 to 102.
    fn chat_open() -> Run {
        let mut run = ready_run();
        opened(&mut run, 1, page(100..103));
        run
    }

    #[test]
    fn send_uses_chat_guid_and_exact_keys() {
        let mut run = chat_open();
        let effects = run.handle(say("  On my way\n"));
        // Only the check for a blank message trims: imsg gets the text as typed.
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({"chat_guid": "iMessage;-;+15555550101", "text": "  On my way\n"}))
            )]
        );
        assert_eq!(tags(&effects), [send_tag(1)]);
        let view = conversation(&effects).expect("no conversation");
        assert_eq!(local_rows(&view), [(1, SendState::Sending)]);
        let row = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Local(1))
            .unwrap();
        assert!(row.from_me && row.sender.is_none());
        assert_eq!(row.body, Body::Text("  On my way\n".to_owned()));
        assert_eq!(row.at, run.now().wall);
    }

    #[test]
    fn blank_text_is_not_sent() {
        let mut run = chat_open();
        for blank in ["", "   ", "\n\t "] {
            let effects = run.handle(say(blank));
            assert!(effects.is_empty(), "{blank:?}: {effects:?}");
        }
        assert_eq!(sends(&run.handle(say(" x "))), 1);
    }

    #[test]
    fn read_only_never_sends() {
        let mut run = ready_run();
        run.state.read_only = true;
        opened(&mut run, 1, page(100..103));
        let mut effects = run.handle(say("On my way"));
        effects.extend(run.ticks_until(secs(120)));
        assert_eq!(sends(&effects), 0);
        assert_eq!(conversation(&effects), None, "no local row");
    }

    #[test]
    fn a_send_while_the_link_is_down_is_not_sent() {
        let mut run = ready_run();
        let effects = run.handle(say("On my way"));
        assert!(effects.is_empty(), "no chat open: {effects:?}");
        opened(&mut run, 1, page(100..103));
        run.handle(ended());
        // The window has let go of the text, so it shows, ready to copy back.
        let effects = run.handle(say("On my way"));
        assert_eq!(sends(&effects), 0, "link down: {effects:?}");
        let view = conversation(&effects).expect("the row not sent");
        assert_eq!(local_rows(&view), [(1, SendState::NotSent)]);
        let row = view.messages.iter().find(|m| m.key == MessageKey::Local(1));
        assert_eq!(
            row.map(|m| &m.body),
            Some(&Body::Text("On my way".to_owned()))
        );

        // Nothing was kept to send once the link is back.
        let mut effects = run.ticks_until(secs(1));
        effects.extend(run.handle(Input::LinkStarted));
        effects.extend(run.answer(STARTUP, ready()));
        effects.extend(run.answer(Tag::Subscribe, json!({"subscription": 2})));
        assert_eq!(sends(&effects), 0);
        let view = conversation(&effects).expect("sending offered again");
        assert_eq!(local_rows(&view), [(1, SendState::NotSent)]);
        assert_eq!(sends(&run.handle(say("On my way"))), 1);
    }

    #[test]
    fn ok_with_id_is_replaced_by_echo() {
        let mut run = chat_open();
        run.handle(say("On my way"));
        let effects = run.answer(send_tag(1), json!({"ok": true, "id": 900, "guid": "S900"}));
        assert_eq!(
            local_rows(&conversation(&effects).unwrap()),
            [(1, SendState::Sent)]
        );
        // One row, not two: the stored row takes the local one's place.
        let view = conversation(&run.handle(live(own_row(900, "On my way")))).unwrap();
        assert_eq!(ids(&view), [100, 101, 102, 900]);

        // The echo can come first; the answer's id then names a row already shown.
        run.handle(say("Parking now"));
        let view = conversation(&run.handle(live(own_row(901, "Parking now")))).unwrap();
        assert_eq!(ids(&view), [100, 101, 102, 900, 901]);
        run.answer(send_tag(2), json!({"ok": true, "id": 901}));

        // Or a page of history carries it, as when the chat loads again.
        run.handle(say("See you"));
        run.answer(send_tag(3), json!({"ok": true, "id": 902}));
        let reload = json!({"messages": [own_row(902, "See you")]});
        let view = conversation(&run.answer(run.tag(1, false), reload)).unwrap();
        assert_eq!(ids(&view), [100, 101, 102, 900, 901, 902]);
    }

    #[test]
    fn not_started_is_not_sent() {
        let mut run = chat_open();
        run.handle(say("On my way"));
        let effects = run.answer_error(send_tag(1), delivery_error(-32603, true, "not_started"));
        let view = conversation(&effects).unwrap();
        assert_eq!(local_rows(&view), [(1, SendState::NotSent)]);
        // Nothing to clear: the link stays, and only a new Enter sends again.
        assert!(!effects.contains(&Effect::StopLink), "{effects:?}");
        assert!(view.can_send);
        assert_eq!(sends(&run.ticks_until(secs(120))), 0);
    }

    #[test]
    fn maybe_sent_is_never_retried() {
        let mut run = chat_open();
        run.handle(say("On my way"));
        let view = conversation(&run.answer_error(send_tag(1), maybe_sent())).unwrap();
        assert_eq!(local_rows(&view), [(1, SendState::MaybeSent)]);
        let mut later = run.ticks_until(secs(600));
        // Nor once a new link is up.
        later.extend(run.handle(ended()));
        later.extend(run.ticks_until(secs(601)));
        later.extend(run.handle(Input::LinkStarted));
        later.extend(run.answer(STARTUP, ready()));
        later.extend(run.answer(Tag::Subscribe, json!({"subscription": 2})));
        later.extend(run.ticks_until(secs(1200)));
        assert_eq!(sends(&later), 0);
        let view = conversation(&later).unwrap();
        assert_eq!(local_rows(&view), [(1, SendState::MaybeSent)]);
    }

    #[test]
    fn self_chat_received_copy_does_not_settle() {
        let mut run = chat_open();
        run.handle(say("Note to self"));
        run.answer_error(send_tag(1), maybe_sent());
        // A chat with yourself stores each message twice: once sent, once received.
        let mut received = own_row(900, "Note to self");
        received["is_from_me"] = json!(false);
        let view = conversation(&run.handle(live(received))).unwrap();
        assert_eq!(local_rows(&view), [(1, SendState::MaybeSent)]);

        let view = conversation(&run.handle(live(own_row(901, "Note to self")))).unwrap();
        assert_eq!(ids(&view), [100, 101, 102, 900, 901]);
        assert!(view.messages[4].from_me);
    }

    #[test]
    fn blocked_lane_restarts_link() {
        let mut run = chat_open();
        run.handle(say("On my way"));
        let effects = run.answer_error(
            send_tag(1),
            delivery_error(-32004, false, "still_in_flight"),
        );
        assert_eq!(
            effects[..4],
            [
                Effect::Emit(Event::Notice(Notice::SendBlocked)),
                Effect::StopLink,
                Effect::StartLink,
                Effect::Emit(Event::Link(LinkState::Reconnecting {
                    attempt: 1,
                    retry_in: Duration::ZERO
                })),
            ]
        );
        let view = conversation(&effects).unwrap();
        assert_eq!(local_rows(&view), [(1, SendState::NotSent)]);
        assert!(!view.can_send);

        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        let view = conversation(&run.answer(Tag::Subscribe, json!({"subscription": 2}))).unwrap();
        assert!(view.can_send);
        assert_eq!(sends(&run.handle(say("Again"))), 1);
    }

    #[test]
    fn blocked_lane_waits_for_the_sends_in_flight() {
        let mut run = chat_open();
        run.handle(say("first"));
        run.handle(say("second"));
        let effects = run.answer_error(
            send_tag(1),
            delivery_error(-32004, false, "still_in_flight"),
        );
        // Stopping the link now would lose the second send's answer.
        assert!(!effects.contains(&Effect::StopLink), "{effects:?}");
        let view = conversation(&effects).unwrap();
        assert_eq!(
            local_rows(&view),
            [(1, SendState::NotSent), (2, SendState::Sending)]
        );
        assert!(!view.can_send);
        let effects = run.handle(say("third"));
        assert_eq!(sends(&effects), 0, "{effects:?}");
        assert_eq!(
            local_rows(&conversation(&effects).unwrap()),
            [
                (1, SendState::NotSent),
                (2, SendState::Sending),
                (3, SendState::NotSent)
            ]
        );

        let effects = run.answer(send_tag(2), json!({"ok": true}));
        assert_eq!(
            effects[..3],
            [
                Effect::StopLink,
                Effect::StartLink,
                Effect::Emit(Event::Link(LinkState::Reconnecting {
                    attempt: 1,
                    retry_in: Duration::ZERO
                })),
            ]
        );
        assert_eq!(
            local_rows(&conversation(&effects).unwrap()),
            [
                (1, SendState::NotSent),
                (2, SendState::Sent),
                (3, SendState::NotSent)
            ]
        );
    }

    #[test]
    fn a_blocked_lane_is_told_once() {
        let mut run = chat_open();
        run.handle(say("first"));
        run.handle(say("second"));
        let blocked = || delivery_error(-32004, false, "still_in_flight");
        let mut effects = run.answer_error(send_tag(1), blocked());
        // The second send was queued behind the first, so the lane refuses it too.
        effects.extend(run.answer_error(send_tag(2), blocked()));
        let notices = events(&effects)
            .into_iter()
            .filter(|event| **event == Event::Notice(Notice::SendBlocked))
            .count();
        assert_eq!(notices, 1, "{effects:?}");
        assert_eq!(
            local_rows(&conversation(&effects).unwrap()),
            [(1, SendState::NotSent), (2, SendState::NotSent)]
        );
    }

    #[test]
    fn ok_without_id_settles_on_an_own_row_with_its_text() {
        let mut run = chat_open();
        run.handle(say("Same text"));
        run.handle(say("Same text"));
        run.answer(send_tag(1), json!({"ok": true}));
        let view = conversation(&run.answer(send_tag(2), json!({"ok": true}))).unwrap();
        assert_eq!(
            local_rows(&view),
            [(1, SendState::Sent), (2, SendState::Sent)]
        );
        // Neither another chat's row nor other text is its echo.
        let mut elsewhere = own_row(900, "Same text");
        elsewhere["chat_id"] = json!(2);
        run.handle(live(elsewhere));
        let view = conversation(&run.handle(live(own_row(901, "Other text")))).unwrap();
        assert_eq!(local_rows(&view).len(), 2);

        // Each row settles one send, the oldest first, spacing aside.
        let view = conversation(&run.handle(live(own_row(902, " Same text\n")))).unwrap();
        assert_eq!(local_rows(&view), [(2, SendState::Sent)]);
        let view = conversation(&run.handle(live(own_row(903, "Same text")))).unwrap();
        assert_eq!(ids(&view), [100, 101, 102, 901, 902, 903]);
    }

    #[test]
    fn an_echo_before_the_answer_settles_the_send() {
        let mut run = chat_open();
        run.handle(say("On my way"));
        // The echo can beat an answer that says only that the send may have gone.
        let view = conversation(&run.handle(live(own_row(900, "On my way")))).unwrap();
        assert_eq!(ids(&view), [100, 101, 102, 900]);
        assert!(local_rows(&view).is_empty(), "{view:?}");
        run.answer_error(send_tag(1), maybe_sent());

        // A row that came while no send could claim it is not kept for a later one.
        run.handle(live(own_row(901, "Again")));
        run.handle(say("Again"));
        let view = conversation(&run.answer(send_tag(2), json!({"ok": true}))).unwrap();
        assert_eq!(local_rows(&view), [(2, SendState::Sent)]);
    }

    #[test]
    fn an_echo_hides_its_sending_row() {
        let mut run = chat_open();
        run.handle(say("hi"));
        let view = conversation(&run.handle(live(own_row(900, "hi")))).unwrap();
        assert_eq!(ids(&view), [100, 101, 102, 900]);
        assert!(local_rows(&view).is_empty(), "{view:?}");
        // The answer changes nothing the user sees.
        let effects = run.answer(send_tag(1), json!({"ok": true, "id": 900}));
        assert!(conversation(&effects).is_none(), "{effects:?}");
    }

    #[test]
    fn one_echo_hides_one_of_two_sending_rows() {
        let mut run = chat_open();
        run.handle(say("hi"));
        run.handle(say("hi"));
        let view = conversation(&run.handle(live(own_row(900, "hi")))).unwrap();
        assert_eq!(local_rows(&view), [(2, SendState::Sending)]);
    }

    #[test]
    fn an_echo_in_another_chat_hides_nothing() {
        let mut run = chat_open();
        run.handle(say("hi"));
        let mut other = own_row(900, "hi");
        other["chat_id"] = json!(2);
        run.handle(live(other));
        let view = conversation(&run.handle(live(own_row(901, "other")))).unwrap();
        assert_eq!(local_rows(&view), [(1, SendState::Sending)]);
    }

    #[test]
    fn a_not_sent_answer_brings_the_row_back() {
        let mut run = chat_open();
        run.handle(say("hi"));
        run.handle(live(own_row(900, "hi")));
        let effects = run.answer_error(send_tag(1), delivery_error(-32603, true, "not_started"));
        let view = conversation(&effects).unwrap();
        assert_eq!(local_rows(&view), [(1, SendState::NotSent)]);
    }

    #[test]
    fn a_row_kept_for_one_send_is_not_a_later_sends_echo() {
        let mut run = chat_open();
        run.handle(say("Same text"));
        // Kept while the first send waits on its answer.
        run.handle(live(own_row(900, "Same text")));
        run.handle(say("Same text"));
        let view = conversation(&run.answer_error(send_tag(2), maybe_sent())).unwrap();
        // The kept row hides the first send only.
        assert_eq!(local_rows(&view), [(2, SendState::MaybeSent)]);
        run.answer(send_tag(1), json!({"ok": true}));
    }

    #[test]
    fn a_row_seen_again_settles_no_second_send() {
        let mut run = chat_open();
        run.handle(say("Same text"));
        run.handle(say("Same text"));
        run.answer_error(send_tag(1), maybe_sent());
        run.answer_error(send_tag(2), maybe_sent());
        let view = conversation(&run.handle(live(own_row(900, "Same text")))).unwrap();
        assert_eq!(local_rows(&view), [(2, SendState::MaybeSent)]);
        // As after a resubscribe from an earlier row; the next row shows the chat again.
        run.handle(live(own_row(900, "Same text")));
        let view = conversation(&run.handle(live(incoming(1, 901, &at(901))))).unwrap();
        assert_eq!(local_rows(&view), [(2, SendState::MaybeSent)]);
    }

    #[test]
    fn a_send_the_link_never_took_is_not_sent() {
        let mut run = chat_open();
        run.handle(say("one"));
        run.handle(say("two"));
        run.handle(not_sent(send_tag(1)));
        let busy = Input::RequestFailed {
            tag: send_tag(2),
            error: LinkError::Busy,
        };
        let view = conversation(&run.handle(busy)).unwrap();
        assert_eq!(
            local_rows(&view),
            [(1, SendState::NotSent), (2, SendState::NotSent)]
        );
    }

    #[test]
    fn an_answer_short_of_a_clear_ok_may_have_sent() {
        let mut run = chat_open();
        run.handle(say("one"));
        run.handle(say("two"));
        run.handle(say("three"));
        run.answer(send_tag(1), json!({"ok": false}));
        run.answer(send_tag(2), json!("garbled"));
        let view = conversation(&run.refuse(send_tag(3))).unwrap();
        assert_eq!(
            local_rows(&view),
            [
                (1, SendState::MaybeSent),
                (2, SendState::MaybeSent),
                (3, SendState::MaybeSent)
            ]
        );
    }

    #[test]
    fn a_send_in_flight_when_the_link_goes_may_have_sent() {
        let mut run = chat_open();
        run.handle(say("one"));
        run.handle(say("two"));
        run.handle(live(own_row(900, "one")));
        // No answer can come any more; the echo already seen settles the first send.
        let view = conversation(&run.handle(ended())).unwrap();
        assert_eq!(local_rows(&view), [(2, SendState::MaybeSent)]);

        run.ticks_until(secs(1));
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        run.answer(Tag::Subscribe, json!({"subscription": 2}));
        run.handle(say("three"));
        // A link the state stops itself takes its answers with it too.
        run.handle(notify(&fixture("notify-overflow.json")));
        let effects = run.refuse(Tag::Subscribe);
        assert_eq!(
            effects[..2],
            [Effect::StopLink, reconnecting_in(2, secs(2))]
        );
        assert_eq!(
            local_rows(&conversation(&effects).unwrap()),
            [(2, SendState::MaybeSent), (3, SendState::MaybeSent)]
        );
    }

    #[test]
    fn drop_marks_pending_maybe_sent() {
        let mut run = chat_open();
        run.handle(say("one"));
        run.handle(say("two"));
        // The first answer names its row, which has not arrived yet.
        run.answer(send_tag(1), json!({"ok": true, "id": 900}));
        let end = Input::Link(LinkEvent::Ended {
            exit: LinkExit::SshFailed,
            stderr_tail: Vec::new(),
            unanswered: vec![send_tag(2)],
        });
        let view = conversation(&run.handle(end)).unwrap();
        assert_eq!(
            local_rows(&view),
            [(1, SendState::Sent), (2, SendState::MaybeSent)]
        );
        assert!(!view.can_send);

        // Nothing goes out again on its own once the link is back.
        run.ticks_until(secs(1));
        let mut effects = link_up(&mut run);
        effects.extend(run.ticks_until(secs(120)));
        assert_eq!(sends(&effects), 0);
    }

    /// A loaded row of chat 1 at `created_at`.
    fn row_at(id: i64, created_at: &str) -> Value {
        let mut row = row(id, "hello");
        row["created_at"] = json!(created_at);
        row
    }

    #[test]
    fn local_rows_stay_with_their_chat() {
        let mut run = ready_run();
        // Around the start of the run's clock, so the send falls among them.
        let rows = json!({"messages": [
            row_at(10, "1969-12-31T23:59:00Z"),
            row_at(11, "1970-01-01T00:00:00Z"),
            row_at(12, "1970-01-01T00:01:00Z"),
        ]});
        opened(&mut run, 1, rows.clone());
        run.handle(say("Hello"));
        let view = conversation(&run.handle(open(2))).unwrap();
        assert!(local_rows(&view).is_empty(), "{view:?}");

        let view = conversation(&run.handle(open(1))).unwrap();
        let keys: Vec<MessageKey> = view.messages.iter().map(|m| m.key).collect();
        // By time, after a loaded row of the same instant.
        assert_eq!(
            keys,
            [
                MessageKey::Row(10),
                MessageKey::Row(11),
                MessageKey::Local(1),
                MessageKey::Row(12)
            ]
        );
        assert_eq!(local_rows(&view), [(1, SendState::Sending)]);
    }

    /// The photo on message 103 of history-direct.json.
    const PHOTO: &str = "/Users/example/Library/Messages/Attachments/ab/11/IMG_0001.heic";
    const PHOTO_BYTES: Option<u64> = Some(2_048_000);

    fn open_attachment(message_id: i64, index: usize) -> Input {
        Input::Action(Action::OpenAttachment { message_id, index })
    }

    fn photo(state: AttachmentState) -> Effect {
        attachment_event(103, 0, state)
    }

    fn photo_failed(error: AttachError) -> Effect {
        photo(AttachmentState::Failed(error))
    }

    fn photo_copied(result: Result<PathBuf, AttachError>) -> Input {
        Input::Fetch(FetchOutcome {
            message_id: 103,
            index: 0,
            result,
        })
    }

    fn photo_opened(result: Result<(), String>) -> Input {
        Input::Opened {
            message_id: 103,
            index: 0,
            result,
        }
    }

    /// Connected over ssh when `remote`, else locally, with chat 1 open on history-direct.json
    /// and `fields` laid over its photo's.
    fn photo_open(remote: bool, fields: &Value) -> Run {
        let mut run = Run::with(remote);
        run.connect(ready());
        run.answer(run.list_tag(), chats());
        let mut page = fixture("history-direct.json");
        let photo = page["messages"][2]["attachments"][0]
            .as_object_mut()
            .unwrap();
        for (key, value) in fields.as_object().unwrap() {
            photo.insert(key.clone(), value.clone());
        }
        opened(&mut run, 1, page);
        run
    }

    /// Where the photo is copied to in ssh mode.
    fn photo_cached() -> PathBuf {
        PathBuf::from("/synthetic/cache/attachments/MSG-0003-0/IMG_0001.heic")
    }

    #[test]
    fn local_mode_opens_original() {
        let mut run = photo_open(false, &json!({}));
        assert_eq!(
            run.handle(open_attachment(103, 0)),
            [Effect::Open {
                message_id: 103,
                index: 0,
                path: PathBuf::from(PHOTO)
            }]
        );
        assert_eq!(
            run.handle(photo_opened(Ok(()))),
            [photo(AttachmentState::Opened)]
        );
    }

    #[test]
    fn remote_mode_copies_then_opens() {
        let mut run = photo_open(true, &json!({}));
        assert_eq!(
            run.handle(open_attachment(103, 0)),
            [
                photo(AttachmentState::Fetching {
                    done: 0,
                    total: PHOTO_BYTES
                }),
                Effect::Fetch(FetchJob {
                    message_id: 103,
                    index: 0,
                    remote: PHOTO.to_owned(),
                    dest: photo_cached(),
                }),
            ]
        );
        assert_eq!(
            run.handle(Input::FetchProgress {
                message_id: 103,
                index: 0,
                done: 1024
            }),
            [photo(AttachmentState::Fetching {
                done: 1024,
                total: PHOTO_BYTES
            })]
        );
        assert_eq!(
            run.handle(photo_copied(Ok(photo_cached()))),
            [Effect::Open {
                message_id: 103,
                index: 0,
                path: photo_cached()
            }]
        );
        assert_eq!(
            run.handle(photo_opened(Ok(()))),
            [photo(AttachmentState::Opened)]
        );
    }

    #[test]
    fn a_copy_without_a_transfer_name_keeps_the_files_own() {
        let mut run = photo_open(true, &json!({"transfer_name": null, "total_bytes": null}));
        let effects = run.handle(open_attachment(103, 0));
        assert_eq!(
            effects[0],
            photo(AttachmentState::Fetching {
                done: 0,
                total: None
            })
        );
        let Effect::Fetch(job) = &effects[1] else {
            panic!("no copy: {effects:?}");
        };
        assert_eq!(job.dest, photo_cached());
    }

    #[test]
    fn missing_attachment_fails_fast() {
        for remote in [false, true] {
            let mut run = photo_open(remote, &json!({"missing": true}));
            assert_eq!(
                run.handle(open_attachment(103, 0)),
                [photo_failed(AttachError::Missing)]
            );
            // Nothing was left in flight, so a second try gets the same answer.
            assert_eq!(
                run.handle(open_attachment(103, 0)),
                [photo_failed(AttachError::Missing)]
            );
            let mut run = photo_open(remote, &json!({"original_path": null}));
            assert_eq!(
                run.handle(open_attachment(103, 0)),
                [photo_failed(AttachError::Missing)]
            );
        }
    }

    #[test]
    fn paths_outside_messages_are_refused() {
        for remote in [false, true] {
            for path in [
                "/Users/example/Library/Messages/chat.db",
                "/Users/example/Library/Messages/Attachments/../chat.db",
            ] {
                let mut run = photo_open(remote, &json!({"original_path": path}));
                assert_eq!(
                    run.handle(open_attachment(103, 0)),
                    [photo_failed(AttachError::OutsideMessages)],
                    "{path}"
                );
            }
        }
    }

    #[test]
    fn without_a_database_path_nothing_opens() {
        let mut status = ready();
        status["database"].as_object_mut().unwrap().remove("path");
        for remote in [false, true] {
            let mut run = Run::with(remote);
            run.connect(status.clone());
            run.answer(run.list_tag(), chats());
            opened(&mut run, 1, fixture("history-direct.json"));
            assert_eq!(
                run.handle(open_attachment(103, 0)),
                [photo_failed(AttachError::OutsideMessages)]
            );
        }
    }

    #[test]
    fn an_attachment_in_flight_is_not_asked_again() {
        let mut run = photo_open(true, &json!({}));
        run.handle(open_attachment(103, 0));
        assert_eq!(run.handle(open_attachment(103, 0)), []);
        run.handle(photo_copied(Ok(photo_cached())));
        assert_eq!(run.handle(open_attachment(103, 0)), [], "opening");
        run.handle(photo_opened(Ok(())));
        // Opened, so another open starts over; the copy is then found in the cache.
        let effects = run.handle(open_attachment(103, 0));
        assert!(matches!(effects[..], [_, Effect::Fetch(_)]), "{effects:?}");
    }

    #[test]
    fn a_failed_copy_or_viewer_says_why() {
        let mut run = photo_open(true, &json!({}));
        run.handle(open_attachment(103, 0));
        let failure = AttachError::Fetch("synthetic: the link dropped".to_owned());
        assert_eq!(
            run.handle(photo_copied(Err(failure.clone()))),
            [photo_failed(failure)]
        );
        // Failed, so it can be asked again.
        assert_eq!(run.handle(open_attachment(103, 0)).len(), 2);

        let mut run = photo_open(false, &json!({}));
        run.handle(open_attachment(103, 0));
        assert_eq!(
            run.handle(photo_opened(Err("synthetic: no viewer".to_owned()))),
            [photo_failed(AttachError::Open(
                "synthetic: no viewer".to_owned()
            ))]
        );
    }

    #[test]
    fn an_attachment_not_loaded_is_ignored() {
        let mut run = photo_open(false, &json!({}));
        assert_eq!(run.handle(open_attachment(103, 1)), []);
        assert_eq!(run.handle(open_attachment(999, 0)), []);
        run.handle(Input::Action(Action::CloseChat));
        assert_eq!(run.handle(open_attachment(103, 0)), []);
        // Reports on nothing in flight change nothing.
        assert_eq!(run.handle(photo_opened(Ok(()))), []);
        assert_eq!(run.handle(photo_copied(Ok(photo_cached()))), []);
        assert_eq!(
            run.handle(Input::FetchProgress {
                message_id: 103,
                index: 0,
                done: 1
            }),
            []
        );
    }

    const ATTACHMENTS_DIR: &str = "/Users/example/Library/Messages/Attachments";

    fn ready_with_previews(read_only: bool, prefetch_max_bytes: u64) -> Run {
        let mut run = Run {
            state: State::new(StateConfig {
                timing: Timing::default(),
                read_only,
                remote: true,
                cache_dir: PathBuf::from("/synthetic/cache"),
                seen: SeenMap::default(),
                previews: Some(PreviewSettings { prefetch_max_bytes }),
            }),
            t0: Instant::now(),
            at: Duration::ZERO,
            wall_base: Timestamp::UNIX_EPOCH,
        };
        run.connect(ready());
        run.answer(run.list_tag(), chats());
        run
    }

    fn attachment_msg(chat_id: i64, id: i64, attachments: &[Value]) -> Value {
        json!({
            "id": id,
            "chat_id": chat_id,
            "guid": format!("M{id}"),
            "sender": "+15555550101",
            "is_from_me": false,
            "text": "",
            "created_at": at(id),
            "attachments": attachments,
        })
    }

    fn photo_att(
        name: &str,
        bytes: Option<u64>,
        missing: bool,
        original_path: Option<&str>,
    ) -> Value {
        json!({
            "transfer_name": name,
            "mime_type": "image/heic",
            "total_bytes": bytes,
            "missing": missing,
            "original_path": original_path,
        })
    }

    fn valid_photo_att(id: i64, bytes: Option<u64>) -> Value {
        let path = format!("{ATTACHMENTS_DIR}/ab/{id}.heic");
        photo_att(&format!("IMG_{id}.heic"), bytes, false, Some(&path))
    }

    fn convert_jobs(effects: &[Effect]) -> Vec<&PreviewJob> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::ConvertPreview(job) => Some(job),
                _ => None,
            })
            .collect()
    }

    const NO_IDS: [i64; 0] = [];

    fn convert_ids(effects: &[Effect]) -> Vec<i64> {
        convert_jobs(effects)
            .into_iter()
            .map(|job| job.message_id)
            .collect()
    }

    fn convert_keys(effects: &[Effect]) -> Vec<(i64, usize)> {
        convert_jobs(effects)
            .into_iter()
            .map(|job| (job.message_id, job.index))
            .collect()
    }

    fn load_preview(message_id: i64, index: usize) -> Input {
        Input::Action(Action::LoadPreview { message_id, index })
    }

    fn preview_done(message_id: i64, index: usize, result: Result<PathBuf, String>) -> Input {
        Input::Preview(PreviewOutcome {
            message_id,
            index,
            result,
        })
    }

    fn preview_of(view: &ConversationView, message_id: i64, index: usize) -> &PreviewState {
        let msg = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Row(message_id))
            .unwrap_or_else(|| panic!("message {message_id} missing"));
        &msg.attachments[index].preview
    }

    #[test]
    fn prefetches_newest_20_photos_within_cap_newest_first_two_at_a_time() {
        let mut run = ready_with_previews(false, 10_000);
        let messages: Vec<Value> = (1..=25)
            .map(|id| {
                let att = match id {
                    23 => valid_photo_att(id, Some(10_000)),
                    22 => valid_photo_att(id, Some(20_000)),
                    21 => valid_photo_att(id, None),
                    20 => photo_att(
                        "gone.heic",
                        Some(1_000),
                        true,
                        Some(&format!("{ATTACHMENTS_DIR}/ab/20.heic")),
                    ),
                    19 => json!({
                        "transfer_name": "doc.pdf",
                        "mime_type": "application/pdf",
                        "total_bytes": 1_000,
                        "missing": false,
                        "original_path": format!("{ATTACHMENTS_DIR}/ab/19.pdf"),
                    }),
                    _ => valid_photo_att(id, Some(1_000)),
                };
                attachment_msg(1, id, &[att])
            })
            .collect();

        run.handle(open(1));
        let effects = run.answer(run.tag(1, false), json!({ "messages": messages }));
        let jobs = convert_jobs(&effects);
        assert_eq!(jobs.len(), 2, "{jobs:?}");
        assert_eq!(jobs[0].message_id, 25);
        assert_eq!(
            jobs[0].dest,
            PathBuf::from("/synthetic/cache/previews/M25-0.jpg")
        );
        assert_eq!(jobs[1].message_id, 24);
        assert_eq!(
            jobs[1].dest,
            PathBuf::from("/synthetic/cache/previews/M24-0.jpg")
        );

        let view = conversation(&effects).unwrap();
        for id in 1..=5 {
            assert_eq!(*preview_of(&view, id, 0), PreviewState::None, "older {id}");
        }
        for id in [19, 20, 21, 22] {
            assert_eq!(
                *preview_of(&view, id, 0),
                PreviewState::None,
                "ineligible {id}"
            );
        }
        for id in (6..=18).chain(23..=25) {
            assert_eq!(
                *preview_of(&view, id, 0),
                PreviewState::Loading,
                "eligible {id}"
            );
        }

        // Finishing one starts the next eligible photo (23, skipping 22..=19).
        let p25 = PathBuf::from("/synthetic/cache/previews/M25-0.jpg");
        let effects = run.handle(preview_done(25, 0, Ok(p25.clone())));
        assert_eq!(convert_ids(&effects), [23]);
        assert_eq!(
            *preview_of(&conversation(&effects).unwrap(), 25, 0),
            PreviewState::Ready(p25)
        );

        let effects = run.handle(preview_done(
            24,
            0,
            Ok(PathBuf::from("/synthetic/cache/previews/M24-0.jpg")),
        ));
        assert_eq!(convert_ids(&effects), [18]);

        // Older pages never auto-prefetch.
        run.handle(Input::Action(Action::LoadOlder));
        let older_effects = run.answer(
            run.tag(1, true),
            json!({ "messages": [attachment_msg(1, 0, &[valid_photo_att(0, Some(1_000))])] }),
        );
        assert_eq!(convert_ids(&older_effects), NO_IDS);
        assert_eq!(
            *preview_of(&conversation(&older_effects).unwrap(), 0, 0),
            PreviewState::None
        );
    }

    #[test]
    fn tie_breaking_and_unsent_live_preview_queue_order() {
        // Same timestamp ties break by message_id descending, and attachments on one message
        // order by index ascending; unsending a queued live arrival drops it.
        let mut tied = ready_with_previews(false, 10_000);
        let mut m101 = attachment_msg(1, 101, &[valid_photo_att(101, Some(500))]);
        m101["created_at"] = json!(at(50));
        let mut m102 = attachment_msg(
            1,
            102,
            &[
                valid_photo_att(102, Some(500)),
                valid_photo_att(102, Some(500)),
            ],
        );
        m102["created_at"] = json!(at(50));
        tied.handle(open(1));
        let effects = tied.answer(tied.tag(1, false), json!({ "messages": [m101, m102] }));
        assert_eq!(convert_keys(&effects), [(102, 0), (102, 1)]);

        // Live arrival newer than 101 inserts ahead of 101; another live arrival older than 101
        // is unsent while queued and dropped, as is a queued live arrival in a closed chat.
        let mut m103 = attachment_msg(1, 103, &[valid_photo_att(103, Some(500))]);
        m103["created_at"] = json!(at(60));
        tied.handle(live(m103));
        let mut m100 = attachment_msg(1, 100, &[valid_photo_att(100, Some(500))]);
        m100["created_at"] = json!(at(40));
        tied.handle(live(m100));
        let mut unsent_100 = attachment_msg(1, 100, &[]);
        unsent_100["created_at"] = json!(at(40));
        unsent_100["type"] = json!("unsent");
        unsent_100["unsent_at"] = json!(at(70));
        tied.handle(live(unsent_100));

        let mut closed_99 = attachment_msg(2, 99, &[valid_photo_att(99, Some(500))]);
        closed_99["created_at"] = json!(at(30));
        tied.handle(live(closed_99));
        let mut unsent_99 = attachment_msg(2, 99, &[]);
        unsent_99["created_at"] = json!(at(30));
        unsent_99["type"] = json!("unsent");
        unsent_99["unsent_at"] = json!(at(71));
        tied.handle(live(unsent_99));

        let effects = tied.handle(preview_done(102, 0, Ok(PathBuf::from("/p/102-0.jpg"))));
        assert_eq!(convert_keys(&effects), [(103, 0)]);
        let effects = tied.handle(preview_done(102, 1, Ok(PathBuf::from("/p/102-1.jpg"))));
        assert_eq!(convert_keys(&effects), [(101, 0)]);
        let effects = tied.handle(preview_done(103, 0, Ok(PathBuf::from("/p/103-0.jpg"))));
        assert_eq!(convert_ids(&effects), NO_IDS);
    }

    #[test]
    fn live_photo_in_other_chat_converts_without_emitting_and_is_ready_on_open() {
        let mut run = ready_with_previews(false, 10_000);
        opened(&mut run, 1, json!({ "messages": [row(1, "hello")] }));

        let live_msg = attachment_msg(2, 500, &[valid_photo_att(500, Some(2_000))]);
        let effects = run.handle(live(live_msg.clone()));
        assert!(conversation(&effects).is_none(), "{effects:?}");
        let jobs = convert_jobs(&effects);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].message_id, 500);
        assert_eq!(
            jobs[0].dest,
            PathBuf::from("/synthetic/cache/previews/M500-0.jpg")
        );

        let p500 = PathBuf::from("/synthetic/cache/previews/M500-0.jpg");
        let effects = run.handle(preview_done(500, 0, Ok(p500.clone())));
        assert!(conversation(&effects).is_none(), "{effects:?}");
        assert_eq!(convert_ids(&effects), NO_IDS);

        run.handle(open(2));
        let effects = run.answer(run.tag(2, false), json!({ "messages": [live_msg] }));
        assert_eq!(convert_ids(&effects), NO_IDS);
        let view = conversation(&effects).unwrap();
        assert_eq!(*preview_of(&view, 500, 0), PreviewState::Ready(p500));
    }

    #[test]
    fn click_jumps_the_queue_and_ignores_size_cap() {
        let mut run = ready_with_previews(false, 10 * 1024 * 1024);
        let mut messages: Vec<Value> = vec![attachment_msg(
            1,
            1,
            &[valid_photo_att(1, Some(14 * 1024 * 1024))],
        )];
        for id in 2..=5 {
            messages.push(attachment_msg(1, id, &[valid_photo_att(id, Some(1_000))]));
        }
        run.handle(open(1));
        let effects = run.answer(run.tag(1, false), json!({ "messages": messages }));
        // 5 and 4 start; 3 and 2 are queued; 1 is > cap (None).
        assert_eq!(convert_ids(&effects), [5, 4]);
        assert_eq!(
            *preview_of(&conversation(&effects).unwrap(), 1, 0),
            PreviewState::None
        );

        // Clicking 1 (14 MB) puts it ahead of queued auto-prefetches 3 and 2.
        let effects = run.handle(load_preview(1, 0));
        assert_eq!(convert_ids(&effects), NO_IDS);
        assert_eq!(
            *preview_of(&conversation(&effects).unwrap(), 1, 0),
            PreviewState::Loading
        );

        // Clicking already-queued 2 moves it to the front ahead of 1 and 3.
        let effects = run.handle(load_preview(2, 0));
        assert_eq!(convert_ids(&effects), NO_IDS);

        let done = |id: i64| PathBuf::from(format!("/synthetic/cache/previews/M{id}-0.jpg"));
        assert_eq!(
            convert_ids(&run.handle(preview_done(5, 0, Ok(done(5))))),
            [2]
        );
        assert_eq!(
            convert_ids(&run.handle(preview_done(4, 0, Ok(done(4))))),
            [1]
        );
        assert_eq!(
            convert_ids(&run.handle(preview_done(2, 0, Ok(done(2))))),
            [3]
        );

        // Clicking Ready (5), in-flight (1), out-of-range, or closed chat is a no-op.
        assert_eq!(run.handle(load_preview(5, 0)), []);
        assert_eq!(run.handle(load_preview(1, 0)), []);
        assert_eq!(run.handle(load_preview(5, 9)), []);
        assert_eq!(run.handle(load_preview(999, 0)), []);

        // File and missing attachments stay PreviewState::None on LoadPreview.
        let non_photos = vec![
            attachment_msg(
                2,
                10,
                &[json!({
                    "transfer_name": "doc.pdf",
                    "mime_type": "application/pdf",
                    "total_bytes": 500,
                    "missing": false,
                    "original_path": format!("{ATTACHMENTS_DIR}/ab/10.pdf"),
                })],
            ),
            attachment_msg(
                2,
                11,
                &[photo_att(
                    "gone.heic",
                    Some(500),
                    true,
                    Some(&format!("{ATTACHMENTS_DIR}/ab/11.heic")),
                )],
            ),
        ];
        run.handle(open(2));
        run.answer(run.tag(2, false), json!({ "messages": non_photos }));
        assert_eq!(run.handle(load_preview(10, 0)), []);
        assert_eq!(run.handle(load_preview(11, 0)), []);
        run.handle(Input::Action(Action::CloseChat));
        assert_eq!(run.handle(load_preview(10, 0)), []);
    }

    #[test]
    fn preview_failure_and_validation_errors_report_reason() {
        let mut run = ready_with_previews(false, 10_000);
        let messages = vec![
            attachment_msg(1, 1, &[photo_att("no_path.heic", Some(500), false, None)]),
            attachment_msg(
                1,
                2,
                &[photo_att(
                    "escape.heic",
                    Some(500),
                    false,
                    Some("/etc/passwd"),
                )],
            ),
            attachment_msg(1, 3, &[valid_photo_att(3, Some(500))]),
            attachment_msg(
                1,
                4,
                &[photo_att("big_no_path.heic", Some(50_000), false, None)],
            ),
        ];
        run.handle(open(1));
        let effects = run.answer(run.tag(1, false), json!({ "messages": messages }));
        assert_eq!(convert_ids(&effects), [3]);
        let view = conversation(&effects).unwrap();
        assert_eq!(
            *preview_of(&view, 1, 0),
            PreviewState::Failed(AttachError::Missing.to_string())
        );
        assert_eq!(
            *preview_of(&view, 2, 0),
            PreviewState::Failed(AttachError::OutsideMessages.to_string())
        );

        let effects = run.handle(preview_done(3, 0, Err("sips: bad file".to_owned())));
        let view = conversation(&effects).unwrap();
        assert_eq!(
            *preview_of(&view, 3, 0),
            PreviewState::Failed("sips: bad file".to_owned())
        );

        // Clicking an over-cap photo with missing original_path also sets Failed.
        let effects = run.handle(load_preview(4, 0));
        assert_eq!(convert_ids(&effects), NO_IDS);
        let view = conversation(&effects).unwrap();
        assert_eq!(
            *preview_of(&view, 4, 0),
            PreviewState::Failed(AttachError::Missing.to_string())
        );
        // Clicking a transiently failed photo retries; permanently invalid ones remain Failed with
        // no effects; spurious Input::Preview is a no-op.
        let effects = run.handle(load_preview(3, 0));
        assert_eq!(convert_ids(&effects), [3]);
        assert_eq!(
            *preview_of(&conversation(&effects).unwrap(), 3, 0),
            PreviewState::Loading
        );
        assert_eq!(run.handle(load_preview(1, 0)), []);
        assert_eq!(
            run.handle(preview_done(999, 0, Ok(PathBuf::from("/x.jpg")))),
            []
        );

        // Without database.path, no path is trusted.
        let mut status = ready();
        status["database"].as_object_mut().unwrap().remove("path");
        let mut no_db = Run {
            state: State::new(StateConfig {
                timing: Timing::default(),
                read_only: false,
                remote: true,
                cache_dir: PathBuf::from("/synthetic/cache"),
                seen: SeenMap::default(),
                previews: Some(PreviewSettings {
                    prefetch_max_bytes: 10_000,
                }),
            }),
            t0: Instant::now(),
            at: Duration::ZERO,
            wall_base: Timestamp::UNIX_EPOCH,
        };
        no_db.connect(status);
        no_db.answer(no_db.list_tag(), chats());
        no_db.handle(open(1));
        let effects = no_db.answer(
            no_db.tag(1, false),
            json!({ "messages": [attachment_msg(1, 1, &[valid_photo_att(1, Some(500))])] }),
        );
        assert_eq!(convert_ids(&effects), NO_IDS);
        assert_eq!(
            *preview_of(&conversation(&effects).unwrap(), 1, 0),
            PreviewState::Failed(AttachError::OutsideMessages.to_string())
        );
    }

    #[test]
    fn previews_disabled_fetches_nothing() {
        let mut run = ready_run();
        let msg1 = attachment_msg(1, 1, &[valid_photo_att(1, Some(500))]);
        run.handle(open(1));
        let effects = run.answer(run.tag(1, false), json!({ "messages": [msg1] }));
        assert_eq!(convert_ids(&effects), NO_IDS);
        assert_eq!(
            *preview_of(&conversation(&effects).unwrap(), 1, 0),
            PreviewState::None
        );

        let live_msg = attachment_msg(2, 2, &[valid_photo_att(2, Some(500))]);
        let effects = run.handle(live(live_msg));
        assert_eq!(convert_ids(&effects), NO_IDS);

        assert_eq!(run.handle(load_preview(1, 0)), []);
    }

    #[test]
    fn previews_run_in_read_only_mode() {
        let mut run = ready_with_previews(true, 10_000);
        let messages = vec![
            attachment_msg(1, 1, &[valid_photo_att(1, Some(500))]),
            attachment_msg(1, 2, &[valid_photo_att(2, Some(50_000))]),
        ];
        run.handle(open(1));
        let effects = run.answer(run.tag(1, false), json!({ "messages": messages }));
        assert_eq!(convert_ids(&effects), [1]);
        let effects = run.handle(load_preview(2, 0));
        assert_eq!(convert_ids(&effects), [2]);
    }

    #[test]
    fn switching_chats_drops_unstarted_open_chat_queue() {
        let mut run = ready_with_previews(false, 10_000);
        let messages: Vec<Value> = (11..=14)
            .map(|id| attachment_msg(1, id, &[valid_photo_att(id, Some(500))]))
            .collect();
        run.handle(open(1));
        let effects = run.answer(run.tag(1, false), json!({ "messages": messages }));
        assert_eq!(convert_ids(&effects), [14, 13]);

        // Live arrival in chat 3 is queued (with older timestamp so it stays behind 12/11 if not dropped).
        let live_msg = attachment_msg(3, 5, &[valid_photo_att(5, Some(500))]);
        let effects = run.handle(live(live_msg));
        assert_eq!(convert_ids(&effects), NO_IDS);

        // Switching to chat 2 drops unstarted open-chat items (12, 11), keeping in-flight (14, 13)
        // and live arrival (5).
        run.handle(open(2));
        run.answer(run.tag(2, false), json!({ "messages": [] }));

        let p14 = PathBuf::from("/synthetic/cache/previews/M14-0.jpg");
        let effects = run.handle(preview_done(14, 0, Ok(p14.clone())));
        assert_eq!(convert_ids(&effects), [5]);
        let p13 = PathBuf::from("/synthetic/cache/previews/M13-0.jpg");
        let effects = run.handle(preview_done(13, 0, Ok(p13.clone())));
        assert_eq!(convert_ids(&effects), NO_IDS);
        let effects = run.handle(preview_done(
            5,
            0,
            Ok(PathBuf::from("/synthetic/cache/previews/M5-0.jpg")),
        ));
        assert_eq!(convert_ids(&effects), NO_IDS);

        // Reopening chat 1 hits the cache immediately, shows 14 and 13 Ready, and re-queues 12 and 11.
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects), []);
        assert_eq!(convert_ids(&effects), [12, 11]);
        let view = conversation(&effects).unwrap();
        assert_eq!(*preview_of(&view, 14, 0), PreviewState::Ready(p14));
        assert_eq!(*preview_of(&view, 13, 0), PreviewState::Ready(p13));
        assert_eq!(*preview_of(&view, 12, 0), PreviewState::Loading);
        assert_eq!(*preview_of(&view, 11, 0), PreviewState::Loading);

        // CloseChat drops unstarted open-chat items (11) while leaving in-flight (12) alone;
        // 13 and 14 are already Ready so only 12 finishes.
        let mut extra = attachment_msg(1, 15, &[valid_photo_att(15, Some(500))]);
        extra["created_at"] = json!(at(10));
        let effects = run.handle(live(extra));
        assert_eq!(convert_ids(&effects), NO_IDS);
        run.handle(Input::Action(Action::CloseChat));
        let p12 = PathBuf::from("/synthetic/cache/previews/M12-0.jpg");
        let effects = run.handle(preview_done(12, 0, Ok(p12)));
        assert_eq!(convert_ids(&effects), [15]);
    }

    #[test]
    fn known_contact_and_search_terms_seed_from_chats_and_messages() {
        let mut list = chats();
        // Add an unnamed group whose participant +15555550101 is known via chat 1's contact_name.
        list["chats"].as_array_mut().unwrap().push(json!({
            "id": 5,
            "guid": "iMessage;+;chat000000000000005",
            "name": "chat000000000000005",
            "display_name": "",
            "identifier": "chat000000000000005",
            "last_message_at": "2026-12-07T10:00:00.000Z",
            "is_group": true,
            "participants": ["+15555550101", "+15555550109"]
        }));
        let mut run = Run::new();
        run.connect(ready());
        let effects = run.answer(run.list_tag(), list);
        let views = chat_list(&effects).expect("chat list");
        let by_id = |id: i64| views.iter().find(|c| c.id == id).unwrap();

        // Chat 1: 1:1 with contact_name -> known, search_terms include phone & name.
        assert!(by_id(1).known_contact);
        assert!(by_id(1).search_terms.contains("+15555550101"));
        assert!(by_id(1).search_terms.contains("Alex Example"));

        // Chat 2: named group -> known, search_terms include display name & participants.
        assert!(by_id(2).known_contact);
        assert!(by_id(2).search_terms.contains("Weekend plans"));
        assert!(by_id(2).search_terms.contains("sam@example.com"));

        // Chat 3: unnamed group with unknown participants -> not known.
        assert!(!by_id(3).known_contact);
        assert!(by_id(3).search_terms.contains("+15555550102"));

        // Chat 4: 1:1 handle only -> not known.
        assert!(!by_id(4).known_contact);
        assert_eq!(by_id(4).search_terms, "sam@example.com");

        // Chat 5: unnamed group, but +15555550101 was seeded from chat 1 -> known!
        assert!(by_id(5).known_contact);
        assert_eq!(by_id(5).title, "Alex Example, +15555550109");
        assert!(by_id(5).search_terms.contains("Alex Example"));
        assert!(by_id(5).search_terms.contains("+15555550109"));

        // A live message teaching +15555550102's name flips chat 3 to known_contact.
        let mut msg = incoming(3, 500, "2026-12-09T14:00:00.000Z");
        msg["sender"] = json!("+15555550102");
        msg["sender_name"] = json!("Jordan Example");
        let effects = run.handle(live(msg));
        let views = chat_list(&effects).expect("updated chat list");
        let chat3 = views.iter().find(|c| c.id == 3).unwrap();
        assert!(chat3.known_contact);
        assert!(chat3.search_terms.contains("Jordan Example"));

        // A 1:1 chat without participants or contact_name still gets its learned name in
        // search_terms and flips to known_contact.
        let mut solo = chats();
        solo["chats"].as_array_mut().unwrap().push(json!({
            "id": 6,
            "guid": "iMessage;-;+15555550106",
            "name": "+15555550106",
            "display_name": "",
            "identifier": "+15555550106",
            "last_message_at": "2026-12-06T10:00:00.000Z",
            "is_group": false,
            "participants": []
        }));
        run.tick_at(secs(60));
        run.answer(run.list_tag(), solo);
        let mut dm = incoming(6, 501, "2026-12-09T14:05:00.000Z");
        dm["sender"] = json!("+15555550106");
        dm["sender_name"] = json!("Taylor Example");
        let effects = run.handle(live(dm));
        let views = chat_list(&effects).expect("updated chat list with learned 1:1 name");
        let chat6 = views.iter().find(|c| c.id == 6).unwrap();
        assert_eq!(chat6.title, "Taylor Example");
        assert!(chat6.known_contact);
        assert!(chat6.search_terms.contains("+15555550106"));
        assert!(chat6.search_terms.contains("Taylor Example"));
    }

    #[test]
    fn contacts_loading_event_tracks_warmup_lifecycle() {
        let mut run = Run::new();
        run.start();
        run.handle(Input::LinkStarted);
        let effects = run.answer(STARTUP, pending());
        assert!(events(&effects).contains(&&Event::ContactsLoading(true)));
        run.answer(Tag::Subscribe, json!({"subscription": 1}));
        let mut initial = chats();
        initial["chats"][0]["contact_name"] = json!("");
        run.answer(run.list_tag(), initial);
        run.tick_at(secs(2));
        // Contacts become ready and request a fresh chats.list; ContactsLoading(false) waits for
        // that refresh so known-only lists never flash empty in between.
        let effects = run.answer(CONTACTS, ready());
        assert!(!events(&effects).contains(&&Event::ContactsLoading(false)));
        let effects = run.answer(run.list_tag(), chats());
        let emitted = events(&effects);
        let chats_pos = emitted
            .iter()
            .position(|e| matches!(e, Event::Chats(_)))
            .expect("refreshed chats emitted");
        let done_pos = emitted
            .iter()
            .position(|e| *e == &Event::ContactsLoading(false))
            .expect("ContactsLoading(false) emitted after refresh");
        assert!(chats_pos < done_pos, "{emitted:?}");

        // When contacts are already ready on startup, no ContactsLoading event is emitted.
        let mut fresh = Run::new();
        fresh.start();
        fresh.handle(Input::LinkStarted);
        let effects = fresh.answer(STARTUP, ready());
        assert!(
            !events(&effects)
                .iter()
                .any(|e| matches!(e, Event::ContactsLoading(_)))
        );
    }

    #[test]
    fn search_messages_sends_exact_params_and_resolves_titles() {
        let mut run = ready_run();
        // Global search (no chat_id key).
        let effects = run.handle(Input::Action(Action::SearchMessages {
            query: "  dinner  ".to_owned(),
            chat_id: None,
        }));
        assert_eq!(
            requests(&effects),
            [(
                "messages.search",
                Some(json!({"query": "dinner", "limit": 50}))
            )]
        );
        let [Tag::Search { seq }] = tags(&effects)[..] else {
            panic!("expected search tag: {effects:?}");
        };
        let effects = run.answer(Tag::Search { seq }, fixture("search-messages.json"));
        let emitted = events(&effects);
        let search = emitted
            .iter()
            .find_map(|event| match event {
                Event::SearchResults {
                    query,
                    results,
                    unsupported,
                    error,
                } => Some((query, results, *unsupported, error)),
                _ => None,
            })
            .expect("search results event");
        assert_eq!(search.0, "dinner");
        assert!(!search.2);
        assert_eq!(search.3, &None);
        assert_eq!(search.1.len(), 3);
        // Hit 1: chat 1 is in self.chats -> title "Alex Example".
        assert_eq!(search.1[0].chat_id, 1);
        assert_eq!(search.1[0].chat_title, "Alex Example");
        assert_eq!(search.1[0].sender.as_deref(), Some("Alex Example"));
        assert!(!search.1[0].from_me);
        // Hit 2: chat 9 outside top-100 -> falls back to sender_name "Jordan Example".
        assert_eq!(search.1[1].chat_id, 9);
        assert_eq!(search.1[1].chat_title, "Jordan Example");
        assert_eq!(search.1[1].sender.as_deref(), Some("Jordan Example"));
        // Hit 3: chat 12 outside top-100, own message -> falls back to "Chat #12".
        assert_eq!(search.1[2].chat_id, 12);
        assert_eq!(search.1[2].chat_title, "Chat #12");
        assert_eq!(search.1[2].sender, None);
        assert!(search.1[2].from_me);

        // Chat-scoped search includes chat_id.
        let effects = run.handle(Input::Action(Action::SearchMessages {
            query: "plan".to_owned(),
            chat_id: Some(2),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "messages.search",
                Some(json!({"query": "plan", "limit": 50, "chat_id": 2}))
            )]
        );
    }

    #[test]
    fn search_messages_handles_empty_unsupported_and_stale() {
        // Disconnected emits error without RPC.
        let mut run = Run::new();
        run.start();
        let effects = run.handle(Input::Action(Action::SearchMessages {
            query: "hello".to_owned(),
            chat_id: None,
        }));
        assert_eq!(requests(&effects), []);
        assert_eq!(
            events(&effects),
            [&Event::SearchResults {
                query: "hello".to_owned(),
                results: Vec::new(),
                unsupported: false,
                error: Some("not connected".to_owned()),
            }]
        );

        // Unsupported imsg emits unsupported: true without RPC.
        let mut no_search = ready();
        no_search["methods"] = json!([
            "status",
            "watch.subscribe",
            "chats.list",
            "messages.history",
            "send"
        ]);
        let mut run = Run::new();
        run.connect(no_search);
        let effects = run.handle(Input::Action(Action::SearchMessages {
            query: "hello".to_owned(),
            chat_id: None,
        }));
        assert_eq!(requests(&effects), []);
        assert_eq!(
            events(&effects),
            [&Event::SearchResults {
                query: "hello".to_owned(),
                results: Vec::new(),
                unsupported: true,
                error: None,
            }]
        );

        // Blank query returns empty immediately without RPC.
        let mut run = ready_run();
        let effects = run.handle(Input::Action(Action::SearchMessages {
            query: "   ".to_owned(),
            chat_id: None,
        }));
        assert_eq!(requests(&effects), []);
        assert_eq!(
            events(&effects),
            [&Event::SearchResults {
                query: String::new(),
                results: Vec::new(),
                unsupported: false,
                error: None,
            }]
        );

        // Stale response ignored after a newer search or ClearSearch.
        let first = run.handle(Input::Action(Action::SearchMessages {
            query: "one".to_owned(),
            chat_id: None,
        }));
        let [Tag::Search { seq: seq1 }] = tags(&first)[..] else {
            panic!("expected seq1");
        };
        let second = run.handle(Input::Action(Action::SearchMessages {
            query: "two".to_owned(),
            chat_id: None,
        }));
        let [Tag::Search { seq: seq2 }] = tags(&second)[..] else {
            panic!("expected seq2");
        };
        assert_eq!(
            run.answer(Tag::Search { seq: seq1 }, fixture("search-messages.json")),
            []
        );
        run.handle(Input::Action(Action::ClearSearch));
        assert_eq!(
            run.answer(Tag::Search { seq: seq2 }, fixture("search-messages.json")),
            []
        );
    }

    #[test]
    fn search_messages_handles_rpc_errors_not_sent_and_link_drop() {
        let mut run = ready_run();
        let req = run.handle(Input::Action(Action::SearchMessages {
            query: "a".to_owned(),
            chat_id: None,
        }));
        let [tag] = tags(&req)[..] else { panic!() };
        let err = run.answer_error(
            tag,
            RpcError {
                code: -32601,
                message: "Method not found".to_owned(),
                data: None,
            },
        );
        assert_eq!(
            events(&err),
            [&Event::SearchResults {
                query: "a".to_owned(),
                results: Vec::new(),
                unsupported: true,
                error: None,
            }]
        );

        let req = run.handle(Input::Action(Action::SearchMessages {
            query: "b".to_owned(),
            chat_id: None,
        }));
        let [tag] = tags(&req)[..] else { panic!() };
        let err = run.answer_error(
            tag,
            RpcError {
                code: -32002,
                message: "database unavailable".to_owned(),
                data: None,
            },
        );
        assert_eq!(
            events(&err),
            [&Event::SearchResults {
                query: "b".to_owned(),
                results: Vec::new(),
                unsupported: false,
                error: Some("database unavailable".to_owned()),
            }]
        );

        let req = run.handle(Input::Action(Action::SearchMessages {
            query: "c".to_owned(),
            chat_id: None,
        }));
        let [tag] = tags(&req)[..] else { panic!() };
        let bad = run.answer(tag, json!({"wrong": 1}));
        assert_eq!(
            events(&bad),
            [&Event::SearchResults {
                query: "c".to_owned(),
                results: Vec::new(),
                unsupported: false,
                error: Some("unexpected search response".to_owned()),
            }]
        );

        let req = run.handle(Input::Action(Action::SearchMessages {
            query: "d".to_owned(),
            chat_id: None,
        }));
        let [tag] = tags(&req)[..] else { panic!() };
        let failed = run.handle(Input::RequestFailed {
            tag,
            error: LinkError::Busy,
        });
        assert_eq!(
            events(&failed),
            [&Event::SearchResults {
                query: "d".to_owned(),
                results: Vec::new(),
                unsupported: false,
                error: Some("request not sent".to_owned()),
            }]
        );

        let req = run.handle(Input::Action(Action::SearchMessages {
            query: "e".to_owned(),
            chat_id: None,
        }));
        let [tag] = tags(&req)[..] else { panic!() };
        let dropped = run.handle(ended());
        assert!(events(&dropped).contains(&&Event::SearchResults {
            query: "e".to_owned(),
            results: Vec::new(),
            unsupported: false,
            error: Some("connection lost".to_owned()),
        }));
        assert_eq!(run.answer(tag, fixture("search-messages.json")), []);
    }

    #[test]
    fn open_chat_outside_list_fetches_via_chats_get_and_opens_history() {
        let mut run = ready_run();
        let effects = run.handle(open(9));
        assert_eq!(
            requests(&effects),
            [("chats.get", Some(json!({"chat_id": 9})))]
        );
        let effects = run.answer(run.get_tag(9), fixture("chats-get.json"));
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({"chat_id": 9, "limit": 50, "attachments": true}))
            )]
        );
        let view = conversation(&effects).expect("opened fetched chat");
        assert_eq!(view.chat_id, 9);
        assert_eq!(view.title, "Brunch crew");
        assert!(view.is_group);

        // CloseChat cancels a pending_open before chats.get answers.
        let effects = run.handle(open(10));
        assert_eq!(
            requests(&effects),
            [("chats.get", Some(json!({"chat_id": 10})))]
        );
        run.handle(Input::Action(Action::CloseChat));
        let mut chat10 = fixture("chats-get.json");
        chat10["id"] = json!(10);
        let late = run.answer(run.get_tag(10), chat10);
        assert!(late.is_empty(), "{late:?}");

        // RPC failure, mismatched id, or link drop while pending_open emits OpenChatFailed.
        run.handle(open(11));
        assert_eq!(
            events(&run.refuse(run.get_tag(11))),
            [&Event::OpenChatFailed { chat_id: 11 }]
        );
        run.handle(open(12));
        assert_eq!(
            events(&run.answer(run.get_tag(12), fixture("chats-get.json"))),
            [&Event::OpenChatFailed { chat_id: 12 }]
        );
        run.handle(open(13));
        assert!(events(&run.handle(ended())).contains(&&Event::OpenChatFailed { chat_id: 13 }));
    }

    fn open_at(chat_id: i64, message_id: i64, at: Timestamp) -> Input {
        Input::Action(Action::OpenChatAt {
            chat_id,
            message_id,
            at,
        })
    }

    fn history_kind_tag(chat_id: i64, kind: HistoryKind, open: u64) -> Tag {
        Tag::History {
            chat_id,
            kind,
            open,
        }
    }

    #[test]
    fn open_chat_at_anchors_with_end_plus_one_second_and_sets_has_newer() {
        let mut run = ready_with_previews(false, 10_000);
        let anchor_at = at_time("2026-06-01T12:00:00.250Z");
        let effects = run.handle(open_at(1, 42, anchor_at));
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "end": "2026-06-01T12:00:01.250Z",
                }))
            )]
        );
        assert_eq!(
            tags(&effects),
            [history_kind_tag(1, HistoryKind::Anchor, 1)]
        );
        let loading_view = conversation(&effects).expect("initial anchored view");
        assert!(loading_view.has_newer);
        assert!(!loading_view.loading_newer);

        let mut photo_msg = attachment_msg(1, 42, &[valid_photo_att(42, Some(1_000))]);
        photo_msg["created_at"] = json!("2026-06-01T12:00:00.250Z");
        let mut follow_msg = row(43, "synthetic follow-up");
        follow_msg["created_at"] = json!("2026-06-01T12:00:00.500Z");

        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [follow_msg, photo_msg]}),
        );
        assert!(
            convert_jobs(&effects).is_empty(),
            "anchored open must not queue photo auto-prefetch: {effects:?}"
        );
        assert_eq!(tags(&effects), [history_kind_tag(1, HistoryKind::Newer, 1)]);
        let view = conversation(&effects).expect("anchored conversation");
        assert!(view.has_newer);
        assert!(view.loading_newer);
        assert!(!view.has_older);
        assert_eq!(ids(&view), [42, 43]);

        // An empty anchor page leaves has_older false and auto-starts load_newer from open.anchor.
        let effects = run.handle(open_at(2, 90, anchor_at));
        assert_eq!(
            tags(&effects),
            [history_kind_tag(2, HistoryKind::Anchor, 2)]
        );
        let initial_view = conversation(&effects).expect("initial empty anchored conversation");
        assert!(initial_view.has_newer);
        assert!(!initial_view.loading_newer);
        assert!(!initial_view.has_older);
        let empty = run.answer(
            history_kind_tag(2, HistoryKind::Anchor, 2),
            json!({"messages": []}),
        );
        assert_eq!(tags(&empty), [history_kind_tag(2, HistoryKind::Newer, 2)]);
        let empty_view = conversation(&empty).expect("empty anchor triggers load_newer");
        assert!(empty_view.loading_newer);
        let open_state = run.state.open.as_ref().unwrap();
        assert!(open_state.loaded);
        assert!(!open_state.has_older);
        assert!(open_state.has_newer);
        assert!(open_state.loading_newer);
        assert_eq!(run.handle(Input::Action(Action::LoadOlder)), []);
    }

    #[test]
    fn open_chat_at_is_noop_when_message_already_loaded() {
        let mut run = ready_run();
        let initial = opened(&mut run, 1, page(10..15));
        assert!(!initial.has_newer);
        assert_eq!(ids(&initial), [10, 11, 12, 13, 14]);

        let effects = run.handle(open_at(1, 10, at_time("2026-06-01T12:00:00.000Z")));
        assert!(requests(&effects).is_empty(), "{effects:?}");
        assert!(effects.is_empty(), "{effects:?}");
        assert!(!run.state.open.as_ref().unwrap().has_newer);
        assert_eq!(run.state.open.as_ref().unwrap().generation, 1);

        let anchor_at = at_time("2026-06-01T10:00:00.000Z");
        let effects = run.handle(open_at(1, 2, anchor_at));
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "end": "2026-06-01T10:00:01.000Z",
                }))
            )]
        );
        assert_eq!(
            tags(&effects),
            [history_kind_tag(1, HistoryKind::Anchor, 2)]
        );
        let view = conversation(&effects).expect("bumped generation view");
        assert!(view.has_newer);
        assert!(!view.loading_newer);
    }

    #[test]
    fn open_chat_at_fetches_unlisted_chat_via_chats_get() {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.250Z");
        let effects = run.handle(open_at(99, 777, anchor_at));
        assert_eq!(
            requests(&effects),
            [("chats.get", Some(json!({"chat_id": 99})))]
        );

        let mut fetched = fixture("chats-get.json");
        fetched["id"] = json!(99);
        let effects = run.answer(run.get_tag(99), fetched);
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 99,
                    "limit": 50,
                    "attachments": true,
                    "end": "2026-06-01T12:00:01.250Z",
                }))
            )]
        );
        assert_eq!(
            tags(&effects),
            [history_kind_tag(99, HistoryKind::Anchor, 1)]
        );
        let view = conversation(&effects).expect("opened fetched anchored chat");
        assert_eq!(view.chat_id, 99);
        assert!(view.has_newer);
        assert!(!view.loading_newer);

        // CloseChat cancels a pending anchored open before chats.get answers.
        run.handle(open_at(10, 888, anchor_at));
        run.handle(Input::Action(Action::CloseChat));
        let mut chat10 = fixture("chats-get.json");
        chat10["id"] = json!(10);
        assert_eq!(run.answer(run.get_tag(10), chat10), []);

        // Disconnected or unsupported chats.get emits OpenChatFailed.
        run.handle(ended());
        assert_eq!(
            events(&run.handle(open_at(99, 777, anchor_at))),
            [&Event::OpenChatFailed { chat_id: 99 }]
        );
    }

    fn burst_after(anchor_at: Timestamp) -> Vec<Value> {
        (100..150)
            .map(|id| {
                let offset_ms = u64::try_from(id - 99).unwrap() * 10;
                let ts = anchor_at
                    .checked_add(Duration::from_millis(offset_ms))
                    .unwrap();
                let mut msg = row(id, "burst");
                msg["created_at"] = json!(format!("{ts:.3}"));
                msg
            })
            .collect()
    }

    #[test]
    fn open_chat_at_retries_at_plus_1ms_when_full_page_is_all_after_anchor() {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.250Z");
        run.handle(open_at(1, 42, anchor_at));

        let burst = burst_after(anchor_at);

        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": burst}),
        );
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "end": "2026-06-01T12:00:00.251Z",
                }))
            )]
        );
        assert_eq!(
            tags(&effects),
            [history_kind_tag(1, HistoryKind::AnchorRetry, 1)]
        );
        // Un-anchored burst rows are neither emitted nor merged while AnchorRetry is in flight,
        // and both LoadOlder and premature LoadNewer stay blocked until loaded is true.
        assert!(conversation(&effects).is_none(), "{effects:?}");
        let open_state = run.state.open.as_ref().unwrap();
        assert!(!open_state.loaded);
        assert!(open_state.anchor_retrying);
        assert!(!open_state.has_older);
        assert_eq!(run.handle(Input::Action(Action::LoadOlder)), []);
        assert_eq!(run.handle(Input::Action(Action::LoadNewer)), []);

        let mut anchor_msg = row(42, "anchor target");
        anchor_msg["created_at"] = json!("2026-06-01T12:00:00.250Z");
        let mut before_msg = row(41, "before anchor");
        before_msg["created_at"] = json!("2026-06-01T11:59:59.000Z");

        let effects = run.answer(
            history_kind_tag(1, HistoryKind::AnchorRetry, 1),
            json!({"messages": [anchor_msg, before_msg]}),
        );
        assert_eq!(tags(&effects), [history_kind_tag(1, HistoryKind::Newer, 1)]);
        let view = conversation(&effects).expect("anchored retry view");
        assert!(view.has_newer);
        assert!(view.loading_newer);
        assert!(!view.has_older);
        assert_eq!(ids(&view), [41, 42]);
        let open_state = run.state.open.as_ref().unwrap();
        assert!(open_state.loaded);
        assert!(!open_state.anchor_retrying);

        // Forward paging then brings in the burst rows in order from the anchor.
        let newer = run.answer(
            history_kind_tag(1, HistoryKind::Newer, 1),
            json!({"messages": &burst[..10]}),
        );
        let newer_view = conversation(&newer).expect("newer burst view");
        let expected_ids: Vec<i64> = [41, 42].into_iter().chain(100..110).collect();
        assert_eq!(ids(&newer_view), expected_ids);

        // If any row in a full Anchor page is at or before `at`, no AnchorRetry is issued.
        let mut with_anchor = burst;
        with_anchor[0]["created_at"] = json!("2026-06-01T12:00:00.250Z");
        run.handle(open_at(3, 100, anchor_at));
        let effects = run.answer(
            history_kind_tag(3, HistoryKind::Anchor, 2),
            json!({"messages": with_anchor}),
        );
        assert_eq!(tags(&effects), [history_kind_tag(3, HistoryKind::Newer, 2)]);
        let view3 = conversation(&effects).unwrap();
        assert!(view3.has_older);
        assert!(view3.loading_newer);
    }

    #[test]
    fn open_chat_at_retries_anchor_and_anchor_retry_on_database_unavailable() {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.250Z");
        run.handle(open_at(2, 70, anchor_at));
        run.answer_error(
            history_kind_tag(2, HistoryKind::Anchor, 1),
            database_unavailable(),
        );
        let retry = run.tick_at(secs(1));
        assert_eq!(
            requests(&retry),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 2,
                    "limit": 50,
                    "attachments": true,
                    "end": "2026-06-01T12:00:01.250Z",
                }))
            )]
        );
        assert_eq!(tags(&retry), [history_kind_tag(2, HistoryKind::Anchor, 1)]);

        run.answer(
            history_kind_tag(2, HistoryKind::Anchor, 1),
            json!({"messages": burst_after(anchor_at)}),
        );
        run.answer_error(
            history_kind_tag(2, HistoryKind::AnchorRetry, 1),
            database_unavailable(),
        );
        let retry = run.tick_at(secs(2));
        assert_eq!(
            requests(&retry),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 2,
                    "limit": 50,
                    "attachments": true,
                    "end": "2026-06-01T12:00:00.251Z",
                }))
            )]
        );
        assert_eq!(
            tags(&retry),
            [history_kind_tag(2, HistoryKind::AnchorRetry, 1)]
        );
    }

    #[test]
    fn detached_window_blocks_live_splice_preserves_unread_and_skips_reload() {
        let mut run = ready_run();
        // Mark chat 1 seen first so unread transitions cleanly from false to true.
        run.handle(Input::Action(Action::Seen { chat_id: 1 }));
        let anchor_at = at_time("2026-06-01T12:00:00.250Z");
        run.handle(open_at(1, 42, anchor_at));
        let mut anchor_msg = row(42, "anchor");
        anchor_msg["guid"] = json!("M42");
        anchor_msg["created_at"] = json!("2026-06-01T12:00:00.250Z");
        let view = conversation(&run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [anchor_msg]}),
        ))
        .unwrap();
        assert!(view.has_newer);
        assert_eq!(ids(&view), [42]);

        // Live message for chat 1 updates chat list time & unread, never splices into open.messages.
        let effects = run.handle(live(incoming(1, 500, "2026-12-09T13:00:00.000Z")));
        assert!(
            conversation(&effects).is_none(),
            "detached conversation must not change on new live row: {effects:?}"
        );
        let list = chat_list(&effects).expect("chat list updated");
        let chat1 = list.iter().find(|c| c.id == 1).unwrap();
        assert_eq!(chat1.last_message_at, Some(at_time("2026-12-09T13:00:00Z")));
        assert!(chat1.unread);
        assert_eq!(run.state.chats[0].unread_count, Some(3));

        // Reactions, edits, and unsends targeting already-loaded rows still apply.
        let reaction = live(json!({
            "id": 501,
            "chat_id": 1,
            "guid": "R501",
            "is_from_me": false,
            "sender": "+15555550101",
            "created_at": "2026-12-09T13:01:00.000Z",
            "is_reaction": true,
            "reaction_type": "like",
            "is_reaction_add": true,
            "reacted_to_guid": "p:0/M42",
        }));
        let view = conversation(&run.handle(reaction)).expect("reaction applied");
        assert_eq!(liked_count(&view, 0), 1);

        let edited = live(json!({
            "id": 42,
            "chat_id": 1,
            "guid": "M42",
            "sender": "+15555550101",
            "is_from_me": false,
            "text": "edited anchor",
            "created_at": "2026-06-01T12:00:00.250Z",
            "edited_at": "2026-12-09T13:02:00.000Z",
            "type": "edited",
        }));
        let view = conversation(&run.handle(edited)).expect("edit applied");
        assert_eq!(
            view.messages[0].body,
            Body::Text("edited anchor".to_owned())
        );
        assert!(view.messages[0].edited);
        assert_eq!(liked_count(&view, 0), 1);

        let unsent = live(json!({
            "id": 42,
            "chat_id": 1,
            "guid": "M42",
            "sender": "+15555550101",
            "is_from_me": false,
            "text": "",
            "created_at": "2026-06-01T12:00:00.250Z",
            "unsent_at": "2026-12-09T13:03:00.000Z",
            "type": "unsent",
        }));
        let view = conversation(&run.handle(unsent)).expect("unsend applied");
        assert_eq!(view.messages[0].body, Body::Unsent);

        // Reconnect (relinked) does NOT reload the detached chat with live tail.
        run.handle(ended());
        run.ticks_until(secs(1));
        let effects = link_up(&mut run);
        assert!(
            requests(&effects)
                .iter()
                .all(|(method, _)| *method != "messages.history"),
            "reconnect must not reload detached window: {effects:?}"
        );

        // Overflow does NOT reload the detached chat either.
        let overflow_effects = run.handle(notify(&fixture("notify-overflow.json")));
        assert_eq!(
            requests(&overflow_effects)
                .into_iter()
                .map(|(method, _)| method)
                .collect::<Vec<_>>(),
            ["watch.subscribe"]
        );

        // contacts_status ready does NOT reload the detached chat either.
        let mut pending_run = Run::new();
        pending_run.connect(pending());
        pending_run.answer(pending_run.list_tag(), chats());
        pending_run.handle(open_at(1, 42, anchor_at));
        pending_run.tick_at(secs(2));
        let effects = pending_run.answer(CONTACTS, ready());
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
    }

    #[test]
    fn send_text_and_jump_to_latest_return_to_live_tail() {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.250Z");
        run.handle(open_at(1, 42, anchor_at));
        let view = conversation(&run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row(42, "old message")]}),
        ))
        .unwrap();
        assert!(view.has_newer);

        // JumpToLatest also cancels any pending_open for an unlisted chat.
        run.handle(open(99));
        assert!(run.state.pending_open.is_some());
        let effects = run.handle(Input::Action(Action::JumpToLatest));
        assert!(run.state.pending_open.is_none());
        let mut chat99 = fixture("chats-get.json");
        chat99["id"] = json!(99);
        assert_eq!(run.answer(run.get_tag(99), chat99), []);
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({"chat_id": 1, "limit": 50, "attachments": true}))
            )]
        );
        assert_eq!(
            tags(&effects),
            [history_kind_tag(1, HistoryKind::Initial, 2)]
        );
        let reset_view = conversation(&effects).expect("reset view");
        assert_eq!(reset_view.messages, []);
        assert!(!reset_view.has_newer);
        assert!(!reset_view.loading_newer);

        // Stale response from generation 1 is ignored; generation 2 loads live tail.
        assert_eq!(
            run.answer(
                history_kind_tag(1, HistoryKind::AnchorRetry, 1),
                page(40..42),
            ),
            []
        );
        let live_view =
            conversation(&run.answer(history_kind_tag(1, HistoryKind::Initial, 2), page(200..203)))
                .unwrap();
        assert_eq!(ids(&live_view), [200, 201, 202]);
        assert!(!live_view.has_newer);

        // JumpToLatest while already at live tail is a no-op.
        assert_eq!(run.handle(Input::Action(Action::JumpToLatest)), []);

        // SendText while detached sends AND resets back to the live tail (from cache) with outgoing shown.
        run.handle(open_at(1, 42, anchor_at));
        run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 3),
            json!({"messages": [row(42, "old message")]}),
        );
        let effects = run.handle(say("back to live"));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({"chat_guid": "iMessage;-;+15555550101", "text": "back to live"}))
            )]
        );
        assert_eq!(tags(&effects), [send_tag(1)]);
        let sending_view = conversation(&effects).expect("sending view after jump");
        assert!(!sending_view.has_newer);
        assert!(!sending_view.loading_newer);
        assert_eq!(local_rows(&sending_view), [(1, SendState::Sending)]);
        assert_eq!(sending_view.messages.len(), 4);
        assert!(
            sending_view
                .messages
                .iter()
                .any(|m| m.body == Body::Text("back to live".to_owned()))
        );
    }

    fn ready_with_messages_after() -> Run {
        let mut status = ready();
        status["methods"]
            .as_array_mut()
            .unwrap()
            .push(json!("messages.after"));
        let mut run = Run::new();
        run.connect(status);
        run.answer(run.list_tag(), chats());
        run
    }

    fn set_wall(run: &mut Run, wall: Timestamp) {
        run.wall_base = wall;
    }

    fn ms_after(base: Timestamp, ms: i64) -> Timestamp {
        if ms >= 0 {
            base.checked_add(Duration::from_millis(u64::try_from(ms).unwrap()))
                .unwrap()
        } else {
            base.checked_sub(Duration::from_millis(u64::try_from(-ms).unwrap()))
                .unwrap()
        }
    }

    fn row_ts(id: i64, ts: Timestamp, text: &str) -> Value {
        let mut msg = row(id, text);
        msg["created_at"] = json!(format!("{ts:.3}"));
        msg
    }

    struct FakeHistoryStore {
        rows: Vec<Value>,
        inclusive: bool,
    }

    impl FakeHistoryStore {
        fn query(&self, params: Option<&Value>) -> Value {
            let params = params.expect("messages.history params");
            let limit = usize::try_from(params["limit"].as_u64().unwrap()).unwrap();
            let start = params.get("start").and_then(Value::as_str).map(at_time);
            let end = params.get("end").and_then(Value::as_str).map(at_time);
            let mut matched: Vec<(Timestamp, i64, Value)> = self
                .rows
                .iter()
                .filter_map(|msg| {
                    let ts = at_time(msg["created_at"].as_str().unwrap());
                    let id = msg["id"].as_i64().unwrap();
                    let ok_start = match start {
                        None => true,
                        Some(s) if self.inclusive => ts >= s,
                        Some(s) => ts > s,
                    };
                    let ok_end = match end {
                        None => true,
                        Some(e) if self.inclusive => ts <= e,
                        Some(e) => ts < e,
                    };
                    (ok_start && ok_end).then(|| (ts, id, msg.clone()))
                })
                .collect();
            // imsg returns rows newest-first (date DESC, ROWID DESC).
            matched.sort_by_key(|a| std::cmp::Reverse((a.0, a.1)));
            matched.truncate(limit);
            json!({
                "messages": matched.into_iter().map(|(_, _, msg)| msg).collect::<Vec<_>>()
            })
        }
    }

    #[test]
    fn anchored_open_auto_starts_load_newer_and_near_tail_clears_has_newer() {
        // Path 2 near live tail: Anchor arrival immediately starts forward probe with end: None.
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        set_wall(&mut run, at_time("2026-06-01T12:10:00.000Z"));
        run.handle(open_at(1, 42, anchor_at));
        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "start": "2026-06-01T11:59:59.999Z",
                }))
            )]
        );
        let view = conversation(&effects).expect("anchor view with loading_newer");
        assert!(view.has_newer);
        assert!(view.loading_newer);
        let [forward_tag] = tags(&effects)[..] else {
            panic!("expected single forward tag: {effects:?}");
        };

        let tail_effects = run.answer(
            forward_tag,
            json!({"messages": [
                row_ts(43, ms_after(anchor_at, 60_000), "tail"),
                row_ts(42, anchor_at, "anchor"),
            ]}),
        );
        let settled = conversation(&tail_effects).expect("reattached view");
        assert!(!settled.has_newer);
        assert!(!settled.loading_newer);
        assert_eq!(ids(&settled), [42, 43]);

        // Path 1 near live tail: messages.after with has_more: false clears has_newer.
        let mut after_run = ready_with_messages_after();
        after_run.handle(open_at(1, 42, anchor_at));
        let effects = after_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        assert_eq!(
            requests(&effects),
            [(
                "messages.after",
                Some(json!({"chat_id": 1, "since_rowid": 42, "limit": 50, "attachments": true}))
            )]
        );
        let view = conversation(&effects).expect("after loading view");
        assert!(view.has_newer);
        assert!(view.loading_newer);
        let [after_tag] = tags(&effects)[..] else {
            panic!("expected Tag::After: {effects:?}");
        };
        let done = after_run.answer(
            after_tag,
            json!({
                "messages": [row_ts(43, ms_after(anchor_at, 60_000), "tail")],
                "next_rowid": 43,
                "has_more": false,
            }),
        );
        let final_view = conversation(&done).expect("after settled");
        assert!(!final_view.has_newer);
        assert!(!final_view.loading_newer);
        assert_eq!(ids(&final_view), [42, 43]);
    }

    #[test]
    fn load_newer_uses_messages_after_when_advertised_and_tracks_next_rowid() {
        let mut run = ready_with_messages_after();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        run.handle(open_at(1, 42, anchor_at));
        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [
                row_ts(42, anchor_at, "anchor"),
                row_ts(41, ms_after(anchor_at, -1_000), "before"),
            ]}),
        );
        let [after_tag] = tags(&effects)[..] else {
            panic!("expected Tag::After: {effects:?}");
        };

        // next_rowid (48) exceeds max message id (44) and has_more: true keeps has_newer active.
        let page1 = run.answer(
            after_tag,
            json!({
                "messages": [
                    row_ts(43, ms_after(anchor_at, 1_000), "m43"),
                    row_ts(44, ms_after(anchor_at, 2_000), "m44"),
                ],
                "next_rowid": 48,
                "has_more": true,
            }),
        );
        let view1 = conversation(&page1).expect("page 1 view");
        assert!(view1.has_newer);
        assert!(!view1.loading_newer);
        assert_eq!(ids(&view1), [41, 42, 43, 44]);

        let next_req = run.handle(Input::Action(Action::LoadNewer));
        assert_eq!(
            requests(&next_req),
            [(
                "messages.after",
                Some(json!({"chat_id": 1, "since_rowid": 48, "limit": 50, "attachments": true}))
            )]
        );
        assert!(conversation(&next_req).unwrap().loading_newer);
        let [after_tag_2] = tags(&next_req)[..] else {
            panic!("expected Tag::After");
        };

        // Standalone reaction row applies to M42; omitting next_rowid falls back to max_id (50).
        let reaction_row = json!({
            "id": 49,
            "chat_id": 1,
            "guid": "R49",
            "is_from_me": false,
            "sender": "+15555550101",
            "created_at": "2026-06-01T12:00:05.000Z",
            "is_reaction": true,
            "reaction_type": "like",
            "is_reaction_add": true,
            "reacted_to_guid": "p:0/M42",
        });
        let page2 = run.answer(
            after_tag_2,
            json!({
                "messages": [reaction_row, row_ts(50, ms_after(anchor_at, 6_000), "m50")],
                "has_more": true,
            }),
        );
        let view2 = conversation(&page2).expect("page 2 view");
        assert!(view2.has_newer);
        assert!(!view2.loading_newer);
        assert_eq!(ids(&view2), [41, 42, 43, 44, 50]);
        assert_eq!(liked_count(&view2, 1), 1);

        let next_req_2 = run.handle(Input::Action(Action::LoadNewer));
        assert_eq!(
            requests(&next_req_2),
            [(
                "messages.after",
                Some(json!({"chat_id": 1, "since_rowid": 50, "limit": 50, "attachments": true}))
            )]
        );
        let [after_tag_3] = tags(&next_req_2)[..] else {
            panic!("expected Tag::After");
        };

        // has_more: false clears has_newer and calls reload_open once.
        let page3 = run.answer(
            after_tag_3,
            json!({
                "messages": [row_ts(51, ms_after(anchor_at, 7_000), "m51")],
                "next_rowid": 51,
                "has_more": false,
            }),
        );
        let view3 = conversation(&page3).expect("final view");
        assert!(!view3.has_newer);
        assert!(!view3.loading_newer);
        assert_eq!(ids(&view3), [41, 42, 43, 44, 50, 51]);
        assert_eq!(
            requests(&page3),
            [(
                "messages.history",
                Some(json!({"chat_id": 1, "limit": 50, "attachments": true}))
            )]
        );
        assert_eq!(tags(&page3), [history_kind_tag(1, HistoryKind::Initial, 1)]);
    }

    fn assert_after_rejection_falls_back(code: i64) {
        let mut run = ready_with_messages_after();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        set_wall(&mut run, at_time("2026-06-11T12:00:00.000Z"));
        run.handle(open_at(1, 42, anchor_at));
        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        let [after_tag] = tags(&effects)[..] else {
            panic!("expected Tag::After: {effects:?}");
        };
        let fallback = run.answer_error(after_tag, rpc_error(code));
        assert_eq!(
            requests(&fallback),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "start": "2026-06-01T11:59:59.999Z",
                    "end": "2026-06-01T13:00:00.001Z",
                }))
            )]
        );
        let [path2_tag] = tags(&fallback)[..] else {
            panic!("expected fallback Path 2 tag: {fallback:?}");
        };
        let merged = run.answer(
            path2_tag,
            json!({"messages": [row_ts(43, ms_after(anchor_at, 600_000), "m43")]}),
        );
        let view = conversation(&merged).expect("merged path2 view");
        assert!(view.has_newer);
        assert!(!view.loading_newer);
        assert_eq!(ids(&view), [42, 43]);

        // Prime an after_cursor, then reject a subsequent messages.after call and verify
        // after_cursor is cleared alongside falling back to Path 2.
        let mut prime_run = ready_with_messages_after();
        prime_run.handle(open_at(1, 42, anchor_at));
        let effects = prime_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        let [prime_tag] = tags(&effects)[..] else {
            panic!("expected Tag::After");
        };
        let page1 = prime_run.answer(
            prime_tag,
            json!({
                "messages": [row_ts(43, ms_after(anchor_at, 1_000), "m43")],
                "next_rowid": 43,
                "has_more": true,
            }),
        );
        assert_eq!(
            prime_run.state.open.as_ref().unwrap().after_cursor,
            Some(43)
        );
        assert!(conversation(&page1).is_some());
        let next_after = prime_run.handle(Input::Action(Action::LoadNewer));
        let [reject_tag] = tags(&next_after)[..] else {
            panic!("expected second Tag::After");
        };
        let fallback_from_cursor = prime_run.answer_error(reject_tag, rpc_error(code));
        assert_eq!(prime_run.state.open.as_ref().unwrap().after_cursor, None);
        assert_eq!(requests(&fallback_from_cursor).len(), 1);
        assert_eq!(requests(&fallback_from_cursor)[0].0, "messages.history");

        // Malformed messages.after payload clears loading_newer and newer_probe.
        let mut bad_run = ready_with_messages_after();
        bad_run.handle(open_at(1, 42, anchor_at));
        let effects = bad_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        let [bad_tag] = tags(&effects)[..] else {
            panic!("expected Tag::After");
        };
        let bad = bad_run.answer(bad_tag, json!({"messages": "not-an-array"}));
        let bad_view = conversation(&bad).expect("cleared loading_newer view");
        assert!(!bad_view.loading_newer);
        assert!(bad_run.state.open.as_ref().unwrap().newer_probe.is_none());

        // Subsequent LoadNewer uses Path 2 directly without calling messages.after again.
        let next = run.handle(Input::Action(Action::LoadNewer));
        assert_eq!(requests(&next).len(), 1);
        assert_eq!(requests(&next)[0].0, "messages.history");
    }

    #[test]
    fn load_newer_falls_back_to_history_probe_when_messages_after_rejected() {
        assert_after_rejection_falls_back(-32601);
        assert_after_rejection_falls_back(-32602);
    }

    #[test]
    fn path2_expands_across_quiet_gap_and_reattaches_at_live_tail() {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        set_wall(&mut run, at_time("2026-07-16T12:00:00.000Z"));
        run.handle(open_at(1, 42, anchor_at));
        let mut effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );

        // Escalates +1h, +1d, +7d, +30d across empty windows.
        let expected_windows = [
            ("2026-06-01T11:59:59.999Z", "2026-06-01T13:00:00.001Z"),
            ("2026-06-01T12:59:59.999Z", "2026-06-02T13:00:00.001Z"),
            ("2026-06-02T12:59:59.999Z", "2026-06-09T13:00:00.001Z"),
            ("2026-06-09T12:59:59.999Z", "2026-07-09T13:00:00.001Z"),
        ];
        for (idx, (start, end)) in expected_windows.iter().enumerate() {
            assert_eq!(
                requests(&effects),
                [(
                    "messages.history",
                    Some(json!({
                        "chat_id": 1,
                        "limit": 50,
                        "attachments": true,
                        "start": start,
                        "end": end,
                    }))
                )],
                "step {idx}"
            );
            let [tag] = tags(&effects)[..] else {
                panic!("expected single tag");
            };
            if idx + 1 < expected_windows.len() {
                effects = run.answer(tag, json!({"messages": []}));
            } else {
                effects = run.answer(
                    tag,
                    json!({"messages": [
                        row_ts(44, at_time("2026-06-21T12:01:00.000Z"), "m44"),
                        row_ts(43, at_time("2026-06-21T12:00:00.000Z"), "m43"),
                    ]}),
                );
            }
        }
        let view = conversation(&effects).expect("gap-crossed view");
        assert!(view.has_newer);
        assert!(!view.loading_newer);
        assert_eq!(ids(&view), [42, 43, 44]);

        // Second LoadNewer skips future steps once candidate_end >= now.wall (2026-07-16T12:00Z).
        let mut effects = run.handle(Input::Action(Action::LoadNewer));
        for _ in 0..3 {
            let [tag] = tags(&effects)[..] else {
                panic!("expected tag: {effects:?}");
            };
            assert!(
                requests(&effects)[0]
                    .1
                    .as_ref()
                    .unwrap()
                    .get("end")
                    .is_some()
            );
            effects = run.answer(tag, json!({"messages": []}));
        }
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "start": "2026-06-29T13:00:59.999Z",
                }))
            )]
        );
        let [tail_tag] = tags(&effects)[..] else {
            panic!("expected tail tag");
        };
        let settled = conversation(&run.answer(
            tail_tag,
            json!({"messages": [row_ts(45, at_time("2026-07-15T12:00:00.000Z"), "m45")]}),
        ))
        .expect("live tail view");
        assert!(!settled.has_newer);
        assert!(!settled.loading_newer);
        assert_eq!(ids(&settled), [42, 43, 44, 45]);

        assert_skewed_clock_steps_all_expand_windows(anchor_at);
    }

    fn assert_skewed_clock_steps_all_expand_windows(anchor_at: Timestamp) {
        // When now.wall <= known_empty_up_to, Expanding must NOT clamp to end: None early.
        let mut skewed = ready_run();
        skewed.handle(open_at(1, 42, anchor_at));
        let mut effects = skewed.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        for step in 0..5 {
            assert!(
                requests(&effects)[0]
                    .1
                    .as_ref()
                    .unwrap()
                    .get("end")
                    .is_some(),
                "step {step} should remain bounded when now.wall <= known_empty_up_to"
            );
            let [tag] = tags(&effects)[..] else { panic!() };
            effects = skewed.answer(tag, json!({"messages": []}));
        }
        assert!(
            requests(&effects)[0]
                .1
                .as_ref()
                .unwrap()
                .get("end")
                .is_none()
        );
    }

    fn run_burst_probe(inclusive: bool) {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        set_wall(&mut run, at_time("2026-08-01T12:00:00.000Z"));
        let burst_start = ms_after(anchor_at, 20 * 86_400 * 1_000);
        let mut rows = vec![row_ts(1, anchor_at, "anchor")];
        for i in 0..120 {
            rows.push(row_ts(
                i + 2,
                ms_after(burst_start, i * 60_000),
                "burst message",
            ));
        }
        let store = FakeHistoryStore { rows, inclusive };

        let mut effects = run.handle(open_at(1, 1, anchor_at));
        let mut saw_zero_row_bisect_preserving_high = false;
        let mut prev_empty_bisect_end: Option<Timestamp> = None;
        let mut rpcs = 0;

        while !requests(&effects).is_empty() || run.state.open.as_ref().is_some_and(|o| o.has_newer)
        {
            if let Some(view) = conversation(&effects) {
                let got = ids(&view);
                let expected: Vec<i64> = (1..=i64::try_from(got.len()).unwrap()).collect();
                assert_eq!(got, expected, "silent gap detected (inclusive={inclusive})");
            }
            if requests(&effects).is_empty() {
                effects = run.handle(Input::Action(Action::LoadNewer));
                assert!(
                    !requests(&effects).is_empty(),
                    "LoadNewer emitted no request while has_newer=true"
                );
                continue;
            }
            assert_eq!(requests(&effects).len(), 1);
            let (method, params) = requests(&effects)[0].clone();
            assert_eq!(method, "messages.history");
            let [tag] = tags(&effects)[..] else { panic!() };
            rpcs += 1;
            assert!(rpcs < 80, "too many RPCs (inclusive={inclusive})");

            let p = params.as_ref().unwrap();
            let has_start = p.get("start").is_some();
            let req_end = p.get("end").and_then(Value::as_str).map(at_time);
            if let Some(prev_end) = prev_empty_bisect_end.take()
                && let Some(cur_end) = req_end
                && cur_end > prev_end
            {
                saw_zero_row_bisect_preserving_high = true;
            }

            let resp = store.query(params.as_ref());
            let resp_rows = resp["messages"].as_array().unwrap();
            if has_start && resp_rows.is_empty() && rpcs > 5 {
                prev_empty_bisect_end = req_end;
            }
            effects = run.answer(tag, resp);
        }
        assert!(
            saw_zero_row_bisect_preserving_high,
            "expected a 0-row bisection step while preserving high (inclusive={inclusive})"
        );
        let open = run.state.open.as_ref().unwrap();
        assert!(!open.has_newer);
        assert!(!open.loading_newer);
        let final_ids: Vec<i64> = open.messages.iter().map(|m| m.id).collect();
        let expected_all: Vec<i64> = (1..=121).collect();
        assert_eq!(final_ids, expected_all);
    }

    #[test]
    fn path2_bisects_dense_burst_after_quiet_gap_without_skipping_messages() {
        run_burst_probe(true);
        run_burst_probe(false);
    }

    fn assert_empty_backward_anchor_and_empty_chat(anchor_at: Timestamp) {
        let mut run = ready_run();
        set_wall(&mut run, at_time("2026-06-01T12:10:00.000Z"));
        run.handle(open_at(1, 42, anchor_at));
        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": []}),
        );
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "start": "2026-06-01T11:59:59.999Z",
                }))
            )]
        );
        let view = conversation(&effects).unwrap();
        assert!(!view.has_older);
        assert!(view.has_newer);
        assert!(view.loading_newer);
        let [tag] = tags(&effects)[..] else { panic!() };
        let survivor = conversation(&run.answer(
            tag,
            json!({"messages": [row_ts(50, ms_after(anchor_at, 5_000), "surviving")]}),
        ))
        .unwrap();
        assert_eq!(ids(&survivor), [50]);
        assert!(!survivor.has_newer);
        assert!(!survivor.has_older);

        let mut empty_run = ready_run();
        set_wall(&mut empty_run, at_time("2026-06-01T12:10:00.000Z"));
        empty_run.handle(open_at(1, 42, anchor_at));
        let effects = empty_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": []}),
        );
        let [tag] = tags(&effects)[..] else { panic!() };
        let empty_view = conversation(&empty_run.answer(tag, json!({"messages": []}))).unwrap();
        assert_eq!(ids(&empty_view), NO_IDS);
        assert!(!empty_view.has_newer);
        assert!(!empty_view.has_older);
        assert!(!empty_view.loading_newer);
    }

    fn assert_1ms_saturation_terminates(anchor_at: Timestamp) {
        let mut sat_run = ready_run();
        set_wall(&mut sat_run, at_time("2026-06-01T13:30:00.000Z"));
        let burst_ts = ms_after(anchor_at, 10_000);
        let mut sat_rows = vec![row_ts(1, anchor_at, "anchor")];
        for i in 10..70 {
            sat_rows.push(row_ts(i, burst_ts, "same-ms"));
        }
        sat_rows.push(row_ts(70, ms_after(anchor_at, 20_000), "after-ms"));
        let store = FakeHistoryStore {
            rows: sat_rows,
            inclusive: true,
        };
        let mut effects = sat_run.handle(open_at(1, 1, anchor_at));
        let mut rpcs = 0;
        while !requests(&effects).is_empty()
            || sat_run.state.open.as_ref().is_some_and(|o| o.has_newer)
        {
            if requests(&effects).is_empty() {
                effects = sat_run.handle(Input::Action(Action::LoadNewer));
                assert!(
                    !requests(&effects).is_empty(),
                    "LoadNewer emitted no request while has_newer=true"
                );
                continue;
            }
            let [tag] = tags(&effects)[..] else { panic!() };
            let resp = store.query(requests(&effects)[0].1.as_ref());
            effects = sat_run.answer(tag, resp);
            rpcs += 1;
            assert!(rpcs < 35, "1ms saturation looped");
        }
        let open = sat_run.state.open.as_ref().unwrap();
        assert!(!open.has_newer);
        assert!(open.messages.iter().any(|m| m.id == 70));
    }

    fn assert_forward_db_unavailable_retries(anchor_at: Timestamp) {
        // Tag::After retries via db_retries and recovers.
        let mut after_retry = ready_with_messages_after();
        after_retry.handle(open_at(1, 42, anchor_at));
        let effects = after_retry.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        let [after_tag] = tags(&effects)[..] else {
            panic!()
        };
        assert_eq!(
            after_retry.answer_error(after_tag, database_unavailable()),
            [database_notice()]
        );
        let retry = after_retry.tick_at(secs(1));
        assert_eq!(tags(&retry), [after_tag]);
        let recovered = conversation(&after_retry.answer(
            after_tag,
            json!({
                "messages": [row_ts(43, ms_after(anchor_at, 1_000), "recovered")],
                "next_rowid": 43,
                "has_more": false,
            }),
        ))
        .unwrap();
        assert_eq!(ids(&recovered), [42, 43]);
        assert!(!recovered.has_newer);

        // HistoryKind::Newer retries via db_retries and recovers.
        let mut p2_retry = ready_run();
        set_wall(&mut p2_retry, at_time("2026-06-01T12:10:00.000Z"));
        p2_retry.handle(open_at(1, 42, anchor_at));
        let effects = p2_retry.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        let [newer_tag] = tags(&effects)[..] else {
            panic!()
        };
        assert_eq!(
            p2_retry.answer_error(newer_tag, database_unavailable()),
            [database_notice()]
        );
        let retry = p2_retry.tick_at(secs(1));
        assert_eq!(tags(&retry), [newer_tag]);
        assert_eq!(
            requests(&retry),
            [(
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "start": "2026-06-01T11:59:59.999Z",
                }))
            )]
        );
        let recovered = conversation(&p2_retry.answer(
            newer_tag,
            json!({"messages": [row_ts(43, ms_after(anchor_at, 1_000), "recovered")]}),
        ))
        .unwrap();
        assert_eq!(ids(&recovered), [42, 43]);
        assert!(!recovered.has_newer);
    }

    #[test]
    fn path2_handles_empty_backward_anchor_and_1ms_saturation_and_db_retry() {
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        assert_empty_backward_anchor_and_empty_chat(anchor_at);
        assert_1ms_saturation_terminates(anchor_at);
        assert_forward_db_unavailable_retries(anchor_at);
        assert_bisect_db_retry_and_error_recovery(anchor_at);
        assert_unloaded_anchor_reissues_on_reconnect(anchor_at);
    }

    fn assert_bisect_db_retry_and_error_recovery(anchor_at: Timestamp) {
        // Bisecting phase retries via db_retries and recovers cleanly.
        let mut run = ready_run();
        set_wall(&mut run, at_time("2026-06-01T14:00:00.000Z"));
        run.handle(open_at(1, 1, anchor_at));
        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(1, anchor_at, "anchor")]}),
        );
        let [expand_tag] = tags(&effects)[..] else {
            panic!()
        };
        let disconnected: Vec<Value> = (10..60)
            .rev()
            .map(|id| row_ts(id, ms_after(anchor_at, 600_000 + id * 1_000), "gap"))
            .collect();
        let bisect_effects = run.answer(expand_tag, json!({"messages": disconnected}));
        let [bisect_tag] = tags(&bisect_effects)[..] else {
            panic!()
        };
        assert_eq!(
            run.answer_error(bisect_tag, database_unavailable()),
            [database_notice()]
        );
        let retry = run.tick_at(secs(1));
        assert_eq!(tags(&retry), [bisect_tag]);
        let recovered = conversation(&run.answer(
            bisect_tag,
            json!({"messages": [row_ts(1, anchor_at, "anchor"), row_ts(2, ms_after(anchor_at, 5_000), "bridge")]}),
        ))
        .unwrap();
        assert_eq!(ids(&recovered), [1, 2]);
        assert!(!recovered.loading_newer);
        assert!(recovered.has_newer);

        // RequestFailed (not_sent) on Tag::After and HistoryKind::Newer clears loading_newer.
        let mut after_run = ready_with_messages_after();
        after_run.handle(open_at(1, 42, anchor_at));
        let effects = after_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        let [after_tag] = tags(&effects)[..] else {
            panic!()
        };
        let failed = after_run.handle(not_sent(after_tag));
        let view = conversation(&failed).unwrap();
        assert!(view.has_newer);
        assert!(!view.loading_newer);
        let retry = after_run.handle(Input::Action(Action::LoadNewer));
        let [after_tag_2] = tags(&retry)[..] else {
            panic!()
        };
        let err = after_run.answer_error(after_tag_2, rpc_error(-32603));
        assert!(!conversation(&err).unwrap().loading_newer);
    }

    fn assert_unloaded_anchor_reissues_on_reconnect(anchor_at: Timestamp) {
        let mut run = ready_run();
        run.handle(open_at(1, 42, anchor_at));
        run.handle(ended());
        run.ticks_until(secs(1));
        let effects = link_up(&mut run);
        assert!(
            tags(&effects).contains(&history_kind_tag(1, HistoryKind::Anchor, 1)),
            "unloaded anchor should re-issue on reconnect: {effects:?}"
        );
    }

    fn run_adjacent_ms_burst(inclusive: bool, solo_offset_ms: i64, burst_offset_ms: i64) {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        set_wall(&mut run, at_time("2026-06-01T14:00:00.000Z"));

        let mut rows = vec![
            row_ts(1, anchor_at, "anchor"),
            row_ts(2, ms_after(anchor_at, solo_offset_ms), "solo"),
        ];
        for id in 3..=57 {
            rows.push(row_ts(id, ms_after(anchor_at, burst_offset_ms), "burst"));
        }
        let store = FakeHistoryStore { rows, inclusive };

        run.handle(open_at(1, 1, anchor_at));
        let mut effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(1, anchor_at, "anchor")]}),
        );
        let mut rpcs = 0;
        while !requests(&effects).is_empty() || run.state.open.as_ref().is_some_and(|o| o.has_newer)
        {
            if let Some(view) = conversation(&effects) {
                let got = ids(&view);
                if got.iter().any(|&id| id >= 3) {
                    assert!(
                        got.contains(&2),
                        "adjacent-ms message 2 was skipped before burst (inclusive={inclusive}): {got:?}"
                    );
                }
            }
            if requests(&effects).is_empty() {
                effects = run.handle(Input::Action(Action::LoadNewer));
                assert!(
                    !requests(&effects).is_empty(),
                    "LoadNewer emitted no request while has_newer=true"
                );
                continue;
            }
            let [tag] = tags(&effects)[..] else { panic!() };
            let resp = store.query(requests(&effects)[0].1.as_ref());
            effects = run.answer(tag, resp);
            rpcs += 1;
            assert!(
                rpcs < 35,
                "adjacent-ms burst looped (inclusive={inclusive})"
            );
        }

        let open = run.state.open.as_ref().unwrap();
        assert!(!open.has_newer);
        assert!(!open.loading_newer);
        let final_ids: Vec<i64> = open.messages.iter().map(|m| m.id).collect();
        let expected: Vec<i64> = [1, 2].into_iter().chain(8..=57).collect();
        assert_eq!(final_ids, expected, "inclusive={inclusive}");
    }

    #[test]
    fn anchor_retry_reissues_on_reconnect_and_recovers_from_failure() {
        let anchor_at = at_time("2026-06-01T12:00:00.250Z");

        // Link drop while AnchorRetry is in flight re-issues AnchorRetry (at + 1 ms) on reconnect.
        let mut run = ready_run();
        run.handle(open_at(1, 42, anchor_at));
        let retry_effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": burst_after(anchor_at)}),
        );
        assert_eq!(
            tags(&retry_effects),
            [history_kind_tag(1, HistoryKind::AnchorRetry, 1)]
        );
        run.handle(ended());
        run.ticks_until(secs(1));
        let reconnect_effects = link_up(&mut run);
        assert!(
            tags(&reconnect_effects).contains(&history_kind_tag(1, HistoryKind::AnchorRetry, 1)),
            "in-flight AnchorRetry should re-issue on reconnect: {reconnect_effects:?}"
        );
        assert_eq!(
            requests(&reconnect_effects)
                .into_iter()
                .find(|(method, _)| *method == "messages.history"),
            Some((
                "messages.history",
                Some(json!({
                    "chat_id": 1,
                    "limit": 50,
                    "attachments": true,
                    "end": "2026-06-01T12:00:00.251Z",
                }))
            ))
        );
        let mut anchor_msg = row(42, "anchor target");
        anchor_msg["created_at"] = json!("2026-06-01T12:00:00.250Z");
        let settled = run.answer(
            history_kind_tag(1, HistoryKind::AnchorRetry, 1),
            json!({"messages": [anchor_msg]}),
        );
        assert_eq!(tags(&settled), [history_kind_tag(1, HistoryKind::Newer, 1)]);
        let open_state = run.state.open.as_ref().unwrap();
        assert!(open_state.loaded);
        assert!(!open_state.anchor_retrying);

        // Non-retryable RPC error on AnchorRetry keeps loaded=false and anchor_retrying=true so
        // reconnect re-issues AnchorRetry instead of treating an empty view as loaded.
        let mut err_run = ready_run();
        err_run.handle(open_at(1, 42, anchor_at));
        err_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": burst_after(anchor_at)}),
        );
        let failed = err_run.answer_error(
            history_kind_tag(1, HistoryKind::AnchorRetry, 1),
            rpc_error(-32603),
        );
        assert!(requests(&failed).is_empty(), "{failed:?}");
        let err_open = err_run.state.open.as_ref().unwrap();
        assert!(!err_open.loaded);
        assert!(err_open.anchor_retrying);
        assert!(!err_open.loading_newer);
        err_run.handle(ended());
        err_run.ticks_until(secs(1));
        let err_reconnect = link_up(&mut err_run);
        assert!(
            tags(&err_reconnect).contains(&history_kind_tag(1, HistoryKind::AnchorRetry, 1)),
            "failed AnchorRetry should re-issue on reconnect: {err_reconnect:?}"
        );

        // not_sent (closed link) on AnchorRetry also keeps loaded=false so reconnect recovers.
        let mut not_sent_run = ready_with_messages_after();
        not_sent_run.handle(open_at(2, 70, anchor_at));
        not_sent_run.answer(
            history_kind_tag(2, HistoryKind::Anchor, 1),
            json!({"messages": burst_after(anchor_at)}),
        );
        let failed =
            not_sent_run.handle(not_sent(history_kind_tag(2, HistoryKind::AnchorRetry, 1)));
        assert!(requests(&failed).is_empty(), "{failed:?}");
        let ns_open = not_sent_run.state.open.as_ref().unwrap();
        assert!(!ns_open.loaded);
        assert!(ns_open.anchor_retrying);
        assert!(!ns_open.loading_newer);
        not_sent_run.handle(ended());
        not_sent_run.ticks_until(secs(1));
        let ns_reconnect = link_up(&mut not_sent_run);
        assert!(
            tags(&ns_reconnect).contains(&history_kind_tag(2, HistoryKind::AnchorRetry, 1)),
            "closed AnchorRetry should re-issue on reconnect: {ns_reconnect:?}"
        );
    }

    #[test]
    fn path2_isolates_adjacent_millisecond_message_before_burst() {
        // 1 message at T + 1 ms and >=50 burst messages at T + 2 ms under inclusive filtering.
        run_adjacent_ms_burst(true, 1, 2);
        // 1 message at T and >=50 burst messages at T + 1 ms under exclusive filtering.
        run_adjacent_ms_burst(false, 0, 1);
    }

    #[test]
    fn seeded_rowid_from_history_and_after_settles_maybe_sent_on_reconnect() {
        let sent_row = json!({
            "id": 111,
            "chat_id": 1,
            "guid": "MSG-0111",
            "is_from_me": true,
            "text": "Check in",
            "created_at": "2026-12-09T12:35:00.000Z",
            "attachments": [],
            "reactions": [],
        });

        // 1. Watch replay arrives before messages.history reload.
        let mut watch_first = direct_open();
        assert_eq!(watch_first.state.seeded_rowid, Some(110));
        assert_eq!(watch_first.state.watch_rowid, None);
        watch_first.handle(say("Check in"));
        watch_first.handle(ended());
        watch_first.ticks_until(secs(1));
        watch_first.handle(Input::LinkStarted);
        let startup = watch_first.answer(STARTUP, ready());
        assert_eq!(
            requests(&startup)[0],
            (
                "watch.subscribe",
                Some(json!({
                    "attachments": true,
                    "include_reactions": true,
                    "since_rowid": 110,
                }))
            )
        );
        watch_first.answer(Tag::Subscribe, json!({"subscription": 2}));

        let view = conversation(&watch_first.handle(live(sent_row.clone()))).unwrap();
        assert!(view.messages.iter().all(|m| m.send_state.is_none()));
        assert_eq!(
            view.messages
                .iter()
                .filter(|m| m.key == MessageKey::Row(111))
                .count(),
            1
        );
        assert_eq!(watch_first.state.watch_rowid, Some(111));

        let mut reloaded = fixture("history-direct.json");
        reloaded["messages"]
            .as_array_mut()
            .unwrap()
            .push(sent_row.clone());
        let after_reload = watch_first.answer(watch_first.tag(1, false), reloaded.clone());
        assert!(conversation(&after_reload).is_none());
        assert_eq!(watch_first.state.seeded_rowid, Some(111));

        // 2. messages.history reload beats watch replay: history does not advance watch_rowid or
        // push echoes, so the subsequent watch replay is still fresh and settles MaybeSent cleanly.
        let mut history_first = direct_open();
        assert_eq!(history_first.state.seeded_rowid, Some(110));
        assert_eq!(history_first.state.watch_rowid, None);
        history_first.handle(say("Check in"));
        history_first.handle(ended());
        history_first.ticks_until(secs(1));
        history_first.handle(Input::LinkStarted);
        let startup = history_first.answer(STARTUP, ready());
        assert_eq!(
            requests(&startup)[0],
            (
                "watch.subscribe",
                Some(json!({
                    "attachments": true,
                    "include_reactions": true,
                    "since_rowid": 110,
                }))
            )
        );
        history_first.answer(Tag::Subscribe, json!({"subscription": 2}));

        let mid = conversation(&history_first.answer(history_first.tag(1, false), reloaded))
            .expect("history reload view");
        assert_eq!(local_rows(&mid), [(1, SendState::MaybeSent)]);
        assert_eq!(history_first.state.seeded_rowid, Some(111));
        assert_eq!(history_first.state.watch_rowid, None);
        assert!(history_first.state.echoes.is_empty());

        let settled = conversation(&history_first.handle(live(sent_row))).unwrap();
        assert!(settled.messages.iter().all(|m| m.send_state.is_none()));
        assert_eq!(
            settled
                .messages
                .iter()
                .filter(|m| m.key == MessageKey::Row(111))
                .count(),
            1
        );
        assert_eq!(history_first.state.watch_rowid, Some(111));
    }

    #[test]
    fn messages_after_seeds_seeded_rowid_without_moving_watch_rowid() {
        let mut after_run = ready_with_messages_after();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        after_run.handle(open_at(1, 42, anchor_at));
        after_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        assert_eq!(after_run.state.seeded_rowid, Some(42));
        assert_eq!(after_run.state.watch_rowid, None);
        after_run.answer(
            Tag::After {
                chat_id: 1,
                open: 1,
            },
            json!({
                "messages": [row_ts(44, at_time("2026-06-01T12:01:00.000Z"), "newer")],
                "next_rowid": 48,
                "has_more": true,
            }),
        );
        assert_eq!(after_run.state.seeded_rowid, Some(48));
        assert_eq!(after_run.state.watch_rowid, None);
    }

    #[test]
    fn initial_unseeded_history_does_not_falsely_settle_pending_send() {
        let mut run = ready_run();
        assert_eq!(run.state.watch_rowid, None);
        assert_eq!(run.state.seeded_rowid, None);
        run.handle(open(1));
        run.handle(say("Yes, noon works."));
        run.answer_error(send_tag(1), maybe_sent());

        let effects = run.answer(run.tag(1, false), fixture("history-direct.json"));
        let view = conversation(&effects).expect("initial history view");
        assert_eq!(local_rows(&view), [(1, SendState::MaybeSent)]);
        assert_eq!(run.state.seeded_rowid, Some(110));
        assert_eq!(run.state.watch_rowid, None);

        let mut sending_run = ready_run();
        sending_run.handle(open(1));
        sending_run.handle(say("Yes, noon works."));
        let effects = sending_run.answer(sending_run.tag(1, false), fixture("history-direct.json"));
        let view = conversation(&effects).expect("initial history view");
        assert_eq!(local_rows(&view), [(1, SendState::Sending)]);
        assert!(sending_run.state.echoes.is_empty());
    }

    #[test]
    fn history_batches_never_hide_or_falsely_settle_sends_across_anchor_or_chat_switch() {
        // 1. jump_to_latest from an older anchor: a newer historical own row (id 120) must not
        // hide a Sending row or falsely settle a MaybeSent row.
        for settle_as_maybe in [false, true] {
            let mut run = ready_run();
            let anchor_at = at_time("2026-06-01T12:00:00.000Z");
            run.handle(open_at(1, 50, anchor_at));
            run.answer(
                history_kind_tag(1, HistoryKind::Anchor, 1),
                json!({"messages": [row_ts(50, anchor_at, "old anchor")]}),
            );
            assert_eq!(run.state.seeded_rowid, Some(50));
            assert_eq!(run.state.watch_rowid, None);

            let sent = run.handle(say("Duplicate text"));
            assert!(
                tags(&sent).contains(&history_kind_tag(1, HistoryKind::Initial, 2)),
                "sending while viewing an older anchor jumps to latest: {sent:?}"
            );
            if settle_as_maybe {
                run.answer_error(send_tag(1), maybe_sent());
            }

            let view = conversation(&run.answer(
                history_kind_tag(1, HistoryKind::Initial, 2),
                json!({"messages": [own_row(120, "Duplicate text")]}),
            ))
            .expect("jump_to_latest initial history view");
            let expected = if settle_as_maybe {
                SendState::MaybeSent
            } else {
                SendState::Sending
            };
            assert_eq!(local_rows(&view), [(1, expected)]);
            assert!(run.state.echoes.is_empty());
            assert_eq!(run.state.seeded_rowid, Some(120));
            assert_eq!(run.state.watch_rowid, None);
        }

        // 2. Switching from Chat 1 (id 100) to Chat 2 and sending before Chat 2's initial history
        // arrives: Chat 2's historical own row (id 120) must not hide or falsely settle the send.
        for settle_as_maybe in [false, true] {
            let mut run = ready_run();
            opened(&mut run, 1, json!({"messages": [row(100, "chat 1")]}));
            assert_eq!(run.state.seeded_rowid, Some(100));

            run.handle(open(2));
            run.handle(say("Chat two echo"));
            if settle_as_maybe {
                run.answer_error(send_tag(1), maybe_sent());
            }

            let mut chat2_hist_own = own_row(120, "Chat two echo");
            chat2_hist_own["chat_id"] = json!(2);
            let view =
                conversation(&run.answer(run.tag(2, false), json!({"messages": [chat2_hist_own]})))
                    .expect("chat 2 initial history view");
            let expected = if settle_as_maybe {
                SendState::MaybeSent
            } else {
                SendState::Sending
            };
            assert_eq!(local_rows(&view), [(1, expected)]);
            assert!(run.state.echoes.is_empty());
            assert_eq!(run.state.seeded_rowid, Some(120));
            assert_eq!(run.state.watch_rowid, None);
        }
    }

    #[test]
    fn out_of_band_history_does_not_advance_watch_rowid_past_other_chat() {
        // Seed watch_rowid = 100, load higher-rowid (102) history in Chat 1, then verify:
        // (a) reconnect before row 101 still subscribes with since_rowid = 100,
        // (b) a subsequent watch row 101 in Chat 2 is still fresh (increments unread), and
        // (c) a subsequent watch row 101 in Chat 2 settles a MaybeSent send in Chat 2.
        let mut unread_run = ready_run();
        unread_run.handle(live(incoming(1, 100, "2026-12-09T13:00:00.000Z")));
        assert_eq!(unread_run.state.watch_rowid, Some(100));

        opened(
            &mut unread_run,
            1,
            json!({"messages": [row(102, "newer in chat 1")]}),
        );
        assert_eq!(unread_run.state.watch_rowid, Some(100));
        assert_eq!(unread_run.state.seeded_rowid, Some(102));

        let before_unread = unread_run
            .state
            .chats
            .iter()
            .find(|c| c.id == 2)
            .unwrap()
            .unread_count
            .unwrap_or(0);
        unread_run.handle(live(incoming(2, 101, "2026-12-09T13:01:00.000Z")));
        assert_eq!(unread_run.state.watch_rowid, Some(101));
        assert_eq!(
            unread_run
                .state
                .chats
                .iter()
                .find(|c| c.id == 2)
                .unwrap()
                .unread_count,
            Some(before_unread + 1)
        );

        // Reconnect before row 101 arrives must subscribe with since_rowid = 100, not 102, and
        // live replay of row 101 in Chat 2 must still settle a MaybeSent send in Chat 2.
        let mut send_run = ready_run();
        send_run.handle(live(incoming(1, 100, "2026-12-09T13:00:00.000Z")));
        let mut chat2_old = row(90, "earlier in chat 2");
        chat2_old["chat_id"] = json!(2);
        opened(&mut send_run, 2, json!({"messages": [chat2_old]}));
        send_run.handle(say("Cross-chat pending"));
        send_run.answer_error(send_tag(1), maybe_sent());

        opened(
            &mut send_run,
            1,
            json!({"messages": [row(102, "newer in chat 1")]}),
        );
        assert_eq!(send_run.state.watch_rowid, Some(100));
        assert_eq!(send_run.state.seeded_rowid, Some(102));

        send_run.handle(ended());
        send_run.ticks_until(secs(1));
        send_run.handle(Input::LinkStarted);
        let startup = send_run.answer(STARTUP, ready());
        assert_eq!(
            requests(&startup)[0],
            (
                "watch.subscribe",
                Some(json!({
                    "attachments": true,
                    "include_reactions": true,
                    "since_rowid": 100,
                }))
            )
        );
        send_run.answer(Tag::Subscribe, json!({"subscription": 2}));

        let mut chat2_echo = own_row(101, "Cross-chat pending");
        chat2_echo["chat_id"] = json!(2);
        send_run.handle(live(chat2_echo));
        assert_eq!(send_run.state.watch_rowid, Some(101));
        assert!(
            send_run.state.sends.is_empty(),
            "watch row 101 must settle MaybeSent send in chat 2"
        );
    }

    #[test]
    fn reaction_change_replaces_existing_reaction_from_same_reactor() {
        let mut run = direct_open();
        // Second reactor also likes MSG-0002.
        let mut other_like = fixture("notify-reaction.json");
        other_like["params"]["message"]["id"] = json!(302);
        other_like["params"]["message"]["sender"] = json!("+15555550102");
        let view = conversation(&run.handle(notify(&other_like))).unwrap();
        assert_eq!(liked_count(&view, 1), 2);

        // First reactor (+15555550101) changes like -> love: replaces their like, keeping other's.
        let mut change = fixture("notify-reaction.json");
        change["params"]["message"]["id"] = json!(303);
        change["params"]["message"]["reaction_type"] = json!("love");
        let view = conversation(&run.handle(notify(&change))).unwrap();
        assert_eq!(liked_count(&view, 1), 1);
        assert!(
            view.messages[1]
                .reactions
                .iter()
                .any(|r| r.kind == "love" && r.count == 1)
        );

        // Duplicate love from same reactor is a no-op.
        let mut dup = change.clone();
        dup["params"]["message"]["id"] = json!(304);
        assert!(conversation(&run.handle(notify(&dup))).is_none());

        // Stale removal of old kind (like) from first reactor leaves love and other's like intact.
        let mut stale_rm = fixture("notify-reaction.json");
        stale_rm["params"]["message"]["id"] = json!(305);
        stale_rm["params"]["message"]["is_reaction_add"] = json!(false);
        assert!(conversation(&run.handle(notify(&stale_rm))).is_none());

        // Removal of love removes first reactor's love only.
        let mut rm_love = change;
        rm_love["params"]["message"]["id"] = json!(306);
        rm_love["params"]["message"]["is_reaction_add"] = json!(false);
        let view = conversation(&run.handle(notify(&rm_love))).unwrap();
        assert_eq!(liked_count(&view, 1), 1);
        assert!(!view.messages[1].reactions.iter().any(|r| r.kind == "love"));
    }

    #[test]
    fn finish_newer_batch_reloads_open_when_reaching_live_tail() {
        let mut run = ready_run();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        set_wall(&mut run, at_time("2026-06-01T12:30:00.000Z"));
        run.handle(open_at(1, 42, anchor_at));
        let effects = run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [row_ts(42, anchor_at, "anchor")]}),
        );
        let [newer_tag] = tags(&effects)[..] else {
            panic!("expected newer tag: {effects:?}");
        };
        let tail = run.answer(
            newer_tag,
            json!({"messages": [row_ts(43, at_time("2026-06-01T12:10:00.000Z"), "tail")]}),
        );
        assert_eq!(tags(&tail), [history_kind_tag(1, HistoryKind::Initial, 1)]);
        let view = conversation(&tail).expect("live tail view");
        assert!(!view.has_newer);
    }

    #[test]
    fn add_row_guards_unread_and_updates_last_message_at_after_history() {
        // 1. History beats watch for row 301 in open chat 1: watch still advances last_message_at.
        let mut run = ready_run();
        let mut with_301 = fixture("history-direct.json");
        with_301["messages"].as_array_mut().unwrap().push(json!({
            "id": 301,
            "chat_id": 1,
            "guid": "MSG-0201",
            "sender": "+15555550101",
            "sender_name": "Alex Example",
            "is_from_me": false,
            "is_read": false,
            "text": "Running late",
            "created_at": "2026-12-09T13:00:00.000Z",
            "attachments": [],
            "reactions": [],
        }));
        opened(&mut run, 1, with_301);
        let effects = run.handle(notify(&fixture("notify-new.json")));
        let list = chat_list(&effects).expect("chat list should update last_message_at");
        assert_eq!(
            list[0].last_message_at,
            Some(at_time("2026-12-09T13:00:00Z"))
        );
        // Row 301 is not duplicated in open.messages.
        assert_eq!(run.state.open.as_ref().unwrap().messages.len(), 4);

        // 2. Duplicate delivery for a closed chat does not increment unread_count twice.
        let before = run
            .state
            .chats
            .iter()
            .find(|c| c.id == 2)
            .unwrap()
            .unread_count
            .unwrap_or(0);
        let dup_row = incoming(2, 400, "2026-12-09T13:05:00.000Z");
        run.handle(live(dup_row.clone()));
        assert_eq!(
            run.state
                .chats
                .iter()
                .find(|c| c.id == 2)
                .unwrap()
                .unread_count,
            Some(before + 1)
        );
        let again = run.handle(live(dup_row));
        assert!(chat_list(&again).is_none());
        assert_eq!(
            run.state
                .chats
                .iter()
                .find(|c| c.id == 2)
                .unwrap()
                .unread_count,
            Some(before + 1)
        );

        // 3. Unlisted chat that is currently open live passes unread=false to hold().
        run.tick_at(secs(60));
        run.answer(run.list_tag(), json!({"chats": []}));
        run.handle(live(incoming(1, 401, "2026-12-09T13:10:00.000Z")));
        assert_eq!(run.state.held.get(&1).unwrap().unread, 0);
    }

    #[test]
    fn chats_get_deduplicates_in_flight_and_ignores_stale_responses() {
        let mut run = ready_run();
        let first = run.handle(open(9));
        let first_tag = run.get_tag(9);
        assert_eq!(tags(&first), [first_tag]);

        // Repeated open and a live row for chat 9 do not spam duplicate chats.get RPCs.
        assert_eq!(requests(&run.handle(open(9))), []);
        assert_eq!(
            requests(&run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")))),
            []
        );

        // A stale response with a wrong sequence number is ignored.
        let stale = Tag::ChatsGet {
            chat_id: 9,
            seq: 999,
        };
        assert_eq!(run.refuse(stale), []);
        assert!(run.state.pending_open.is_some());
        assert!(run.state.held.contains_key(&9));

        // The active sequence opens chat 9 and preserves the held row's metadata.
        let effects = run.answer(first_tag, fixture("chats-get.json"));
        assert!(chat_list(&effects).is_some());
        assert_eq!(run.state.open.as_ref().unwrap().chat_id, 9);
    }

    #[test]
    fn preview_queue_bounds_live_arrivals_and_evicts_pruned_ready_states() {
        let mut run = ready_with_previews(false, 10_000);
        // Deliver MAX_QUEUED_LIVE_PREVIEWS + 5 live photos across chats without finishing any.
        let total = MAX_QUEUED_LIVE_PREVIEWS + 5;
        for i in 0..total {
            let id = i64::try_from(i + 1).unwrap();
            let mut msg = attachment_msg(2, id, &[valid_photo_att(id, Some(500))]);
            msg["created_at"] = json!(at(id));
            run.handle(live(msg));
        }
        assert_eq!(run.state.previews.in_flight.len(), MAX_CONCURRENT_PREVIEWS);
        assert_eq!(run.state.previews.queue.len(), MAX_QUEUED_LIVE_PREVIEWS);
        // The oldest queued items (3..=5, since 1..=2 are in_flight) were evicted from queue/states.
        for dropped in 3..=5 {
            assert!(!run.state.previews.states.contains_key(&(dropped, 0)));
        }
        assert!(
            run.state
                .previews
                .states
                .contains_key(&(i64::try_from(total).unwrap(), 0))
        );

        // Evicting a Ready preview lets LoadPreview regenerate it.
        let mut evict_run = ready_with_previews(false, 10_000);
        evict_run.handle(open(1));
        evict_run.answer(
            evict_run.tag(1, false),
            json!({"messages": [attachment_msg(1, 10, &[valid_photo_att(10, Some(500))])]}),
        );
        let ready_path = PathBuf::from("/synthetic/cache/previews/MSG-0010-0.jpg");
        evict_run.handle(preview_done(10, 0, Ok(ready_path)));
        assert_eq!(evict_run.handle(load_preview(10, 0)), []);

        let evicted = evict_run.handle(Input::PreviewsEvicted(vec![(10, 0)]));
        let view = conversation(&evicted).expect("conversation updates on eviction");
        assert_eq!(*preview_of(&view, 10, 0), PreviewState::None);
        let reloaded = evict_run.handle(load_preview(10, 0));
        assert_eq!(convert_ids(&reloaded), [10]);
    }

    #[test]
    fn load_older_and_db_retry_pad_end_by_1ms() {
        let mut run = ready_run();
        let mut rows: Vec<Value> = (1..=50)
            .map(|i| {
                row_ts(
                    i,
                    ms_after(at_time("2026-12-09T12:00:00.123Z"), i * 1_000),
                    "m",
                )
            })
            .collect();
        // Sub-millisecond oldest row: .123900Z truncates to .123Z without +1ms padding.
        rows[0]["created_at"] = json!("2026-12-09T12:00:00.123900Z");
        opened(&mut run, 1, json!({"messages": rows}));

        let first = run.handle(Input::Action(Action::LoadOlder));
        assert_eq!(
            requests(&first)[0].1.as_ref().unwrap()["end"],
            json!("2026-12-09T12:00:00.124Z")
        );

        run.answer_error(run.tag(1, true), database_unavailable());
        let retry = run.tick_at(secs(1));
        assert_eq!(
            requests(&retry)[0].1.as_ref().unwrap()["end"],
            json!("2026-12-09T12:00:00.124Z")
        );
    }

    #[test]
    fn chats_list_ignores_out_of_order_stale_responses() {
        let mut run = Run::new();
        run.connect(pending());
        let stale_tag = run.list_tag();
        run.tick_at(secs(2));
        // Contacts become ready before the startup chats.list has answered, issuing seq 2.
        run.answer(CONTACTS, ready());
        let fresh_tag = run.list_tag();
        assert_ne!(stale_tag, fresh_tag);

        // Fresh list (seq 2) arrives first with resolved contact names.
        let fresh_effects = run.answer(fresh_tag, chats());
        let views = chat_list(&fresh_effects).expect("fresh chat list");
        assert_eq!(views[0].title, "Alex Example");

        // Stale list (seq 1) arrives late without contact names and is dropped.
        let mut stale_list = chats();
        stale_list["chats"][0]["contact_name"] = json!("");
        let stale_effects = run.answer(stale_tag, stale_list);
        assert!(chat_list(&stale_effects).is_none());
        assert_eq!(run.state.shown.as_ref().unwrap()[0].title, "Alex Example");
    }

    #[test]
    fn unsent_message_cannot_keep_fetch_or_open_attachments() {
        let mut run = ready_with_previews(true, 10_000);
        let mut unsent_row = attachment_msg(1, 50, &[valid_photo_att(50, Some(500))]);
        unsent_row["unsent_at"] = json!("2026-12-09T12:35:00.000Z");
        let view = opened(&mut run, 1, json!({"messages": [unsent_row]}));
        assert_eq!(view.messages[0].body, Body::Unsent);
        assert_eq!(view.messages[0].attachments, []);
        assert_eq!(
            run.handle(Input::Action(Action::OpenAttachment {
                message_id: 50,
                index: 0,
            })),
            []
        );
        assert_eq!(run.handle(load_preview(50, 0)), []);

        // If an attachment is already fetching when the message is unsent, Fetch completion must
        // not open the file.
        let live_att = attachment_msg(1, 51, &[valid_photo_att(51, Some(500))]);
        run.handle(live(live_att));
        let start_fetch = run.handle(Input::Action(Action::OpenAttachment {
            message_id: 51,
            index: 0,
        }));
        assert!(start_fetch.iter().any(|e| matches!(e, Effect::Fetch(_))));

        let mut unsent_live = attachment_msg(1, 51, &[valid_photo_att(51, Some(500))]);
        unsent_live["type"] = json!("unsent");
        unsent_live["unsent_at"] = json!("2026-12-09T13:05:00.000Z");
        let after_unsend = run.handle(live(unsent_live));
        let view = conversation(&after_unsend).unwrap();
        let msg51 = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Row(51))
            .unwrap();
        assert_eq!(msg51.body, Body::Unsent);
        assert_eq!(msg51.attachments, []);

        let after_fetch = run.handle(Input::Fetch(FetchOutcome {
            message_id: 51,
            index: 0,
            result: Ok(PathBuf::from(
                "/synthetic/cache/attachments/MSG-0051-0/photo.heic",
            )),
        }));
        assert!(
            !after_fetch.iter().any(|e| matches!(e, Effect::Open { .. })),
            "unsent attachment must not open: {after_fetch:?}"
        );
    }

    #[test]
    fn unsent_row_from_history_cancels_in_flight_fetch_and_drops_queued_previews() {
        let mut run = ready_with_previews(true, 10_000);
        // Three photo messages: newest two (55, 54) fill the two preview slots while 53 stays
        // queued so we can verify an unsend arriving via messages.history drops it.
        let mut m53 = attachment_msg(1, 53, &[valid_photo_att(53, Some(500))]);
        m53["created_at"] = json!("2026-12-09T12:00:00.000Z");
        let mut m54 = attachment_msg(1, 54, &[valid_photo_att(54, Some(500))]);
        m54["created_at"] = json!("2026-12-09T12:01:00.000Z");
        let mut m55 = attachment_msg(1, 55, &[valid_photo_att(55, Some(500))]);
        m55["created_at"] = json!("2026-12-09T12:02:00.000Z");
        opened(
            &mut run,
            1,
            json!({"messages": [m53.clone(), m54.clone(), m55.clone()]}),
        );
        assert!(
            run.state
                .previews
                .queue
                .iter()
                .any(|item| item.job.message_id == 53)
        );

        let start_fetch = run.handle(Input::Action(Action::OpenAttachment {
            message_id: 53,
            index: 0,
        }));
        assert!(start_fetch.iter().any(|e| matches!(e, Effect::Fetch(_))));
        assert!(run.state.opening.contains_key(&(53, 0)));

        // Reconnect triggers a history reload where message 53 is now unsent.
        run.handle(ended());
        run.ticks_until(secs(1));
        link_up(&mut run);
        let mut unsent_53 = m53;
        unsent_53["unsent_at"] = json!("2026-12-09T12:05:00.000Z");
        let reloaded = run.answer(
            run.tag(1, false),
            json!({"messages": [unsent_53, m54, m55]}),
        );
        let view = conversation(&reloaded).unwrap();
        let msg53 = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Row(53))
            .unwrap();
        assert_eq!(msg53.body, Body::Unsent);
        assert_eq!(msg53.attachments, []);
        assert!(
            !run.state
                .previews
                .queue
                .iter()
                .any(|item| item.job.message_id == 53)
        );
        assert!(!run.state.opening.contains_key(&(53, 0)));

        let after_fetch = run.handle(Input::Fetch(FetchOutcome {
            message_id: 53,
            index: 0,
            result: Ok(PathBuf::from(
                "/synthetic/cache/attachments/MSG-0053-0/photo.heic",
            )),
        }));
        assert!(
            !after_fetch.iter().any(|e| matches!(e, Effect::Open { .. })),
            "history-unsent attachment must not open: {after_fetch:?}"
        );

        // Defense-in-depth in State::fetched: even if opening still holds an entry for a message
        // marked unsent in the open conversation, Fetch completion clears it without opening.
        run.state.opening.insert((53, 0), Some(500));
        let guarded = run.handle(Input::Fetch(FetchOutcome {
            message_id: 53,
            index: 0,
            result: Ok(PathBuf::from(
                "/synthetic/cache/attachments/MSG-0053-0/photo.heic",
            )),
        }));
        assert!(!guarded.iter().any(|e| matches!(e, Effect::Open { .. })));
        assert!(!run.state.opening.contains_key(&(53, 0)));
    }

    #[test]
    fn reaction_targeting_unsent_message_is_ignored() {
        // 1. Live reaction targeting an unsent message is ignored.
        let mut run = direct_open();
        let mut unsent_102 = incoming(1, 102, "2026-12-09T12:05:00.000Z");
        unsent_102["guid"] = json!("MSG-0002");
        unsent_102["type"] = json!("unsent");
        unsent_102["unsent_at"] = json!("2026-12-09T12:40:00.000Z");
        let after_unsend = conversation(&run.handle(live(unsent_102))).unwrap();
        let msg102 = after_unsend
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Row(102))
            .unwrap();
        assert_eq!(msg102.body, Body::Unsent);
        assert_eq!(msg102.reactions, []);

        let reaction_effects = run.handle(notify(&fixture("notify-reaction.json")));
        assert!(conversation(&reaction_effects).is_none());
        let loaded = run
            .state
            .open
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .find(|m| m.id == 102)
            .unwrap();
        assert!(loaded.unsent);
        assert_eq!(loaded.reactions, []);

        // 2. Replayed reaction via messages.after targeting an unsent message is also ignored.
        let mut after_run = ready_with_messages_after();
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        let mut anchor_unsent = row_ts(42, anchor_at, "gone");
        anchor_unsent["guid"] = json!("MSG-0042");
        anchor_unsent["unsent_at"] = json!("2026-06-01T12:00:30.000Z");
        after_run.handle(open_at(1, 42, anchor_at));
        after_run.answer(
            history_kind_tag(1, HistoryKind::Anchor, 1),
            json!({"messages": [anchor_unsent]}),
        );
        let replayed_reaction = json!({
            "id": 43,
            "chat_id": 1,
            "guid": "R-0043",
            "sender": "+15555550101",
            "is_from_me": false,
            "created_at": "2026-06-01T12:01:00.000Z",
            "is_reaction": true,
            "reaction_type": "love",
            "is_reaction_add": true,
            "reacted_to_guid": "p:0/MSG-0042",
        });
        after_run.answer(
            Tag::After {
                chat_id: 1,
                open: 1,
            },
            json!({
                "messages": [replayed_reaction],
                "next_rowid": 43,
                "has_more": true,
            }),
        );
        let msg42 = after_run
            .state
            .open
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .find(|m| m.id == 42)
            .unwrap();
        assert!(msg42.unsent);
        assert_eq!(msg42.reactions, []);
    }

    fn chats_list_with_ids(ids: std::ops::RangeInclusive<i64>) -> Value {
        let entries: Vec<Value> = ids
            .map(|id| {
                json!({
                    "id": id,
                    "guid": format!("iMessage;-;+1555555{id:04}"),
                    "identifier": format!("+1555555{id:04}"),
                    "contact_name": format!("User {id}"),
                    "is_group": false,
                    "last_message_at": "2026-12-09T12:00:00.000Z",
                    "unread_count": 0,
                })
            })
            .collect();
        json!({ "chats": entries })
    }

    #[test]
    fn chat_cache_reopens_without_history_request_and_evicts_lru() {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(run.list_tag(), chats_list_with_ids(1..=23));

        // Load chat 1 with 205 messages (via 5 pages of older history) and has_older = false.
        let msg_row = |chat_id: i64, id: i64| {
            let mut m = row(id, &format!("c{chat_id}-m{id}"));
            m["chat_id"] = json!(chat_id);
            m
        };
        let page_for = |chat_id: i64, range: std::ops::Range<i64>| {
            let rows: Vec<Value> = range.rev().map(|id| msg_row(chat_id, id)).collect();
            json!({ "messages": rows })
        };
        opened(&mut run, 1, page_for(1, 200..250));
        for start in [150, 100, 50] {
            run.handle(Input::Action(Action::LoadOlder));
            run.answer(run.tag(1, true), page_for(1, start..(start + 50)));
        }
        // Final short page sets has_older = false with 205 messages total (45..250).
        run.handle(Input::Action(Action::LoadOlder));
        let loaded = conversation(&run.answer(run.tag(1, true), page_for(1, 45..50))).unwrap();
        assert_eq!(loaded.messages.len(), 205);
        assert!(!loaded.has_older);

        // Switching to chat 2 stashes chat 1 (trimmed to newest 200 messages, has_older = true).
        opened(&mut run, 2, page_for(2, 10..15));

        // Reopening chat 1 hits cache with zero RPCs, trimmed to newest 200 messages + has_older.
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).expect("cached conversation emitted immediately");
        assert_eq!(view.chat_id, 1);
        assert_eq!(view.messages.len(), 200);
        assert_eq!(ids(&view).first().copied(), Some(50));
        assert_eq!(ids(&view).last().copied(), Some(249));
        assert!(view.has_older);

        // CloseChat stashes chat 1 (200 messages) back into cache; a live arrival while cached
        // appends at the tail, trims the oldest message to stay at 200, and keeps has_older = true.
        run.handle(Input::Action(Action::CloseChat));
        let mut extra = msg_row(1, 250);
        extra["created_at"] = json!("2027-01-16T00:00:00.000Z");
        run.handle(live(extra));
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).unwrap();
        assert_eq!(view.chat_id, 1);
        assert_eq!(view.messages.len(), 200);
        assert_eq!(ids(&view).first().copied(), Some(51));
        assert_eq!(ids(&view).last().copied(), Some(250));
        assert!(view.has_older);

        // Unloaded chat is not cached: switch away before history answers, then reopen.
        run.handle(open(3));
        run.handle(open(1));
        let effects = run.handle(open(3));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");
        run.answer(run.tag(3, false), page_for(3, 1..3));

        // Detached anchor window (has_newer = true) for a never-cached chat is not cached.
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        let mut old_row = row_ts(7, anchor_at, "old");
        old_row["chat_id"] = json!(4);
        run.handle(open_at(4, 7, anchor_at));
        run.answer(
            history_kind_tag(4, HistoryKind::Anchor, run.state.opened),
            json!({ "messages": [old_row] }),
        );
        run.handle(open(1));
        let effects = run.handle(open(4));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");
        run.answer(run.tag(4, false), page_for(4, 1..3));

        // Fill LRU cache past capacity (20): open & load chats 5..=22 while 1, 2, 3, 4 are cached.
        for cid in 5..=22 {
            opened(&mut run, cid, page_for(cid, 1..3));
        }
        // Currently open is 22; cached order (LRU -> MRU) should be 2, 1, 3, 4, 5..=21 (21 closed -> 2 evicted).
        // Let's verify chat 2 (least recently closed) was evicted while chat 1 (touched after 2) survived.
        let effects = run.handle(open(1));
        assert_eq!(
            requests(&effects),
            [],
            "recently touched chat 1 should still be cached"
        );
        // Opening chat 1 stashed 22, evicting chat 3; chat 2 was already evicted earlier.
        let effects = run.handle(open(2));
        assert_eq!(
            requests(&effects).len(),
            1,
            "evicted LRU chat 2 must fetch history again"
        );
    }

    #[test]
    fn chat_cache_stays_live_on_watch_messages_reactions_and_mutations() {
        let mut run = direct_open();
        // Open chat 2 so chat 1 moves into the cache (with rows 101..=104 from history-direct.json).
        opened(&mut run, 2, fixture("history-group.json"));

        // 1. Live incoming message for cached chat 1.
        let live_msg = incoming(1, 105, "2026-12-09T12:20:00.000Z");
        run.handle(live(live_msg.clone()));
        // Duplicate live delivery for the same row id does not duplicate in cache.
        run.handle(live(live_msg));

        // 2. Live reaction on cached chat 1's message 102 (MSG-0002), then reactor changes kind.
        run.handle(notify(&fixture("notify-reaction.json")));
        let mut changed_reaction = fixture("notify-reaction.json");
        changed_reaction["params"]["message"]["id"] = json!(107);
        changed_reaction["params"]["message"]["reaction_type"] = json!("laugh");
        run.handle(notify(&changed_reaction));

        // 3. Live edit on cached chat 1's message 102 keeps its updated reaction.
        let mut edited_102 = incoming(1, 102, "2026-12-09T12:05:00.000Z");
        edited_102["guid"] = json!("MSG-0002");
        edited_102["type"] = json!("edited");
        edited_102["text"] = json!("edited while cached");
        edited_102["edited_at"] = json!("2026-12-09T12:25:00.000Z");
        run.handle(live(edited_102));

        // 4. Live unsend on cached chat 1's message 103 clears its body/reactions.
        let mut unsent_103 = incoming(1, 103, "2026-12-09T12:06:00.000Z");
        unsent_103["guid"] = json!("MSG-0003");
        unsent_103["type"] = json!("unsent");
        unsent_103["unsent_at"] = json!("2026-12-09T12:26:00.000Z");
        run.handle(live(unsent_103));

        // Reopen chat 1 from cache: zero RPCs, all live updates applied.
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).expect("cached conversation");
        assert_eq!(ids(&view), [101, 102, 103, 105]);
        let msg102 = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Row(102))
            .unwrap();
        assert_eq!(msg102.body, Body::Text("edited while cached".to_owned()));
        assert!(msg102.edited);
        assert!(
            msg102.reactions.iter().any(|r| r.kind == "laugh"),
            "reactions kept across edit: {:?}",
            msg102.reactions
        );
        let msg103 = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Row(103))
            .unwrap();
        assert_eq!(msg103.body, Body::Unsent);

        // 5. Send in chat 1, switch to chat 2, echo + send answer settle cleanly with no duplicate.
        run.handle(say("hello from chat 1"));
        run.handle(open(2));
        let mut echo = own_row(110, "hello from chat 1");
        echo["chat_id"] = json!(1);
        run.handle(live(echo));
        run.answer(send_tag(1), json!({ "ok": true, "id": 110 }));

        let effects = run.handle(open(1));
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).unwrap();
        assert_eq!(local_rows(&view), []);
        assert_eq!(
            view.messages
                .iter()
                .filter(|m| m.key == MessageKey::Row(110))
                .count(),
            1
        );
    }

    #[test]
    fn chat_cache_serves_open_chat_at_and_jump_to_latest() {
        let mut run = direct_open();
        // Chat 1 has rows 101..=104; switch to chat 2 so chat 1 is cached.
        opened(&mut run, 2, fixture("history-group.json"));

        // OpenChatAt targeting row 102 (already in cached chat 1) opens from cache without RPC.
        let effects = run.handle(open_at(1, 102, at_time("2026-12-09T12:05:00.000Z")));
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).expect("cached open_chat_at");
        assert_eq!(view.chat_id, 1);
        assert!(!view.has_newer);
        assert_eq!(ids(&view), [101, 102, 103]);

        // OpenChatAt targeting an older row (50) NOT in chat 1 detaches while preserving chat 1's
        // live tail in cache; live rows keep updating that cached live tail.
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        let effects = run.handle(open_at(1, 50, anchor_at));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");
        run.answer(
            history_kind_tag(1, HistoryKind::Anchor, run.state.opened),
            json!({ "messages": [row_ts(50, anchor_at, "old anchor")] }),
        );
        run.handle(live(incoming(1, 109, "2026-12-09T12:30:00.000Z")));

        // JumpToLatest restores the cached live tail (including row 109) with zero RPCs.
        let effects = run.handle(Input::Action(Action::JumpToLatest));
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).expect("cached jump_to_latest");
        assert!(!view.has_newer);
        assert_eq!(ids(&view), [101, 102, 103, 109]);
    }

    #[test]
    fn chat_cache_invalidates_on_reconnect_overflow_and_contacts_ready() {
        // 1. watch.overflow clears cached closed chats.
        let mut run = direct_open();
        opened(&mut run, 2, fixture("history-group.json"));
        run.handle(notify(&json!({
            "jsonrpc": "2.0",
            "method": "watch.overflow",
            "params": { "resume_after_rowid": 104 }
        })));
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");

        // 2. Link drop / reconnect clears cached closed chats.
        let mut run = direct_open();
        opened(&mut run, 2, fixture("history-group.json"));
        run.handle(ended());
        run.tick_at(Timing::default().backoff_start);
        run.connect(ready());
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");

        // 3. Contacts becoming ready clears cached closed chats so handles refresh to names.
        let mut status_no_contacts = ready();
        status_no_contacts["contacts"]["available"] = json!(false);
        let mut run = Run::new();
        run.connect(status_no_contacts);
        run.answer(run.list_tag(), chats());
        opened(&mut run, 1, fixture("history-direct.json"));
        opened(&mut run, 2, fixture("history-group.json"));
        run.tick_at(Timing::default().contacts_poll);
        run.answer(Tag::Status(StatusFor::Contacts), ready());
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");
    }

    #[test]
    fn chat_cache_does_not_stash_stale_open_chat_before_reload_answers() {
        // 1. After watch.overflow, leaving the open chat before reload_open answers must not
        // stash the stale pre-overflow chat into cache.
        let mut run = direct_open();
        run.handle(notify(&json!({
            "jsonrpc": "2.0",
            "method": "watch.overflow",
            "params": { "resume_after_rowid": 103 }
        })));
        opened(&mut run, 2, fixture("history-group.json"));
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");

        // 2. After link drop + reconnect, leaving the open chat before reload_open answers must
        // not stash the stale pre-disconnect chat into cache.
        let mut run = direct_open();
        run.handle(ended());
        run.tick_at(Timing::default().backoff_start);
        run.connect(ready());
        opened(&mut run, 2, fixture("history-group.json"));
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");

        // 3. After Contacts::Ready, leaving the open chat before reload_open answers must not
        // stash messages that still have unresolved handles.
        let mut status_no_contacts = ready();
        status_no_contacts["contacts"]["available"] = json!(false);
        let mut run = Run::new();
        run.connect(status_no_contacts);
        run.answer(run.list_tag(), chats());
        opened(&mut run, 1, fixture("history-direct.json"));
        run.tick_at(Timing::default().contacts_poll);
        run.answer(Tag::Status(StatusFor::Contacts), ready());
        opened(&mut run, 2, fixture("history-group.json"));
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects).len(), 1);
        assert_eq!(requests(&effects)[0].0, "messages.history");
    }

    #[test]
    fn chat_cache_swaps_without_self_evicting_lru_or_trimming_already_open_chat() {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(run.list_tag(), chats_list_with_ids(1..=22));

        let page_for = |chat_id: i64, range: std::ops::Range<i64>| {
            let rows: Vec<Value> = range
                .rev()
                .map(|id| {
                    let mut m = row(id, &format!("c{chat_id}-m{id}"));
                    m["chat_id"] = json!(chat_id);
                    m
                })
                .collect();
            json!({ "messages": rows })
        };

        // Load chats 1..=21: 1..=20 are cached (chat 1 is LRU), chat 21 is currently open.
        for cid in 1..=21 {
            opened(&mut run, cid, page_for(cid, 1..3));
        }

        // Opening the 20th (LRU) cached chat (chat 1) must hit cache with 0 RPCs AND keep all
        // 20 other chats (2..=21) cached without self-evicting chat 1 or shrinking to 19.
        let effects = run.handle(open(1));
        assert_eq!(requests(&effects), [], "LRU 20th cached chat must hit");
        assert_eq!(conversation(&effects).unwrap().chat_id, 1);

        // Chat 2 is now LRU; opening chat 2 must still hit with 0 RPCs.
        let effects = run.handle(open(2));
        assert_eq!(
            requests(&effects),
            [],
            "swapping into cached chat must not evict another entry"
        );
        assert_eq!(conversation(&effects).unwrap().chat_id, 2);

        // Re-issuing OpenChat on the currently open loaded live-tail chat with >200 messages
        // keeps it in place without trimming messages or evicting any cached chat.
        opened(&mut run, 22, page_for(22, 200..250));
        for start in [150, 100, 50] {
            run.handle(Input::Action(Action::LoadOlder));
            run.answer(run.tag(22, true), page_for(22, start..(start + 50)));
        }
        run.handle(Input::Action(Action::LoadOlder));
        let loaded = conversation(&run.answer(run.tag(22, true), page_for(22, 45..50))).unwrap();
        assert_eq!(loaded.messages.len(), 205);

        let effects = run.handle(open(22));
        assert_eq!(requests(&effects), []);
        let reopened = conversation(&effects).unwrap();
        assert_eq!(reopened.messages.len(), 205);
        assert!(!reopened.has_older);
    }

    #[test]
    fn load_newer_reaching_tail_removes_stale_duplicate_from_chat_cache() {
        let mut run = ready_with_messages_after();
        opened(&mut run, 1, fixture("history-direct.json"));
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        run.handle(open_at(1, 50, anchor_at));
        run.answer(
            history_kind_tag(1, HistoryKind::Anchor, run.state.opened),
            json!({ "messages": [row_ts(50, anchor_at, "old anchor")] }),
        );
        // Live tail of chat 1 is cached while detached.
        assert!(run.state.chat_cache.get_mut(1).is_some());

        // Forward paging reaches the live tail: stale duplicate cache entry must be removed,
        // and closing before reload_open answers must not stash the un-reloaded chat.
        run.answer(
            Tag::After {
                chat_id: 1,
                open: run.state.opened,
            },
            json!({ "messages": [], "next_rowid": 103, "has_more": false }),
        );
        assert!(
            run.state.chat_cache.get_mut(1).is_none(),
            "reaching tail must remove chat 1 from chat_cache"
        );
        run.handle(Input::Action(Action::CloseChat));
        let effects = run.handle(open(1));
        assert_eq!(
            requests(&effects).len(),
            1,
            "closing before tail reload_open answers must not serve stale cache"
        );
        assert_eq!(requests(&effects)[0].0, "messages.history");
    }

    fn prefetch_chats(chat_ids: Vec<i64>) -> Input {
        Input::Action(Action::PrefetchChats { chat_ids })
    }

    fn rewrite_chat_id(mut history: Value, chat_id: i64) -> Value {
        for msg in history["messages"].as_array_mut().unwrap() {
            msg["chat_id"] = json!(chat_id);
        }
        history
    }

    fn page_for_chat(chat_id: i64, range: std::ops::Range<i64>) -> Value {
        let rows: Vec<Value> = range
            .rev()
            .map(|id| {
                let mut m = row(id, &format!("c{chat_id}-m{id}"));
                m["chat_id"] = json!(chat_id);
                m
            })
            .collect();
        json!({ "messages": rows })
    }

    fn prefetch_ready(
        previews: Option<PreviewSettings>,
        chat_ids: std::ops::RangeInclusive<i64>,
    ) -> Run {
        let mut run = Run {
            state: State::new(StateConfig {
                timing: Timing::default(),
                read_only: false,
                remote: true,
                cache_dir: PathBuf::from("/synthetic/cache"),
                seen: SeenMap::default(),
                previews,
            }),
            t0: Instant::now(),
            at: Duration::ZERO,
            wall_base: Timestamp::UNIX_EPOCH,
        };
        run.connect(ready());
        run.answer(run.list_tag(), chats_list_with_ids(chat_ids));
        run
    }

    #[test]
    fn prefetch_populates_chat_preview_and_emits_chats_without_photo_previews() {
        let mut run = prefetch_ready(
            Some(PreviewSettings {
                prefetch_max_bytes: 10 * 1024 * 1024,
            }),
            1..=25,
        );
        opened(&mut run, 1, fixture("history-direct.json"));

        let effects = run.handle(prefetch_chats(vec![2, 3, 2, 1, 999]));
        assert_eq!(
            requests(&effects),
            [(
                "messages.history",
                Some(json!({ "chat_id": 2, "limit": 50, "attachments": true }))
            )]
        );
        let [Tag::Prefetch { chat_id: 2, epoch }] = tags(&effects)[..] else {
            panic!("expected single Tag::Prefetch for chat 2: {effects:?}");
        };

        let photos_chat2 = rewrite_chat_id(fixture("history-photos.json"), 2);
        let effects = run.answer(Tag::Prefetch { chat_id: 2, epoch }, photos_chat2);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::ConvertPreview(_))),
            "background prefetch must not schedule photo previews: {effects:?}"
        );
        assert!(
            !events(&effects)
                .iter()
                .any(|e| matches!(e, Event::Conversation(_))),
            "background prefetch must not emit conversation event: {effects:?}"
        );
        let list =
            chat_list(&effects).expect("prefetch must emit Event::Chats when preview populates");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 2)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("Here is the menu")
        );
        assert_eq!(
            tags(&effects),
            [Tag::Prefetch { chat_id: 3, epoch }],
            "next eligible prefetch target must start after previous completes"
        );

        let effects = run.answer(
            Tag::Prefetch { chat_id: 3, epoch },
            page_for_chat(3, 301..304),
        );
        assert!(
            requests(&effects).is_empty(),
            "duplicates, open chat 1, and unknown chat 999 must not be requested: {effects:?}"
        );
        let list = chat_list(&effects).expect("prefetch for chat 3 must emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 3)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("c3-m303")
        );

        let effects = run.handle(open(2));
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).expect("prefetched conversation emitted immediately");
        assert_eq!(view.chat_id, 2);
        assert_eq!(ids(&view), [101, 102, 103, 104, 105]);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::ConvertPreview(_))),
            "opening prefetched chat must schedule initial photo previews: {effects:?}"
        );

        // Evict chat 2 and chat 3 from `chat_cache` by opening 22 other chats; previews must persist.
        for cid in 4..=25 {
            opened(&mut run, cid, page_for_chat(cid, 400 + cid..402 + cid));
        }
        assert!(!run.state.chat_cache.contains_chat(2));
        assert!(!run.state.chat_cache.contains_chat(3));
        run.tick_at(Timing::default().chats_refresh);
        let mut refreshed = chats_list_with_ids(1..=25);
        refreshed["chats"][24]["unread_count"] = json!(1);
        let list = chat_list(&run.answer(run.list_tag(), refreshed))
            .expect("chats.list refresh emits updated ChatView list");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 2)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("Here is the menu")
        );
        assert_eq!(
            list.iter()
                .find(|c| c.id == 3)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("c3-m303")
        );
    }

    fn assert_prefetch_starts_for_chat(effects: &[Effect], chat_id: i64) -> u64 {
        let [
            Tag::Prefetch {
                chat_id: got,
                epoch,
            },
        ] = tags(effects)[..]
        else {
            panic!("expected single Tag::Prefetch for chat {chat_id}: {effects:?}");
        };
        assert_eq!(got, chat_id);
        epoch
    }

    fn assert_no_prefetch_requests(effects: &[Effect], context: &str) {
        assert!(
            !tags(effects)
                .iter()
                .any(|t| matches!(t, Tag::Prefetch { .. })),
            "{context}: {effects:?}"
        );
    }

    fn assert_pauses_until(run: &mut Run, unblock: impl FnOnce(&mut Run) -> Vec<Effect>) {
        let effects = run.handle(prefetch_chats(vec![2]));
        assert_eq!(requests(&effects), []);
        let effects = unblock(run);
        assert_prefetch_starts_for_chat(&effects, 2);
    }

    fn assert_prefetch_waits_for_contacts_and_refresh() {
        // Contacts::Polling and contacts_refresh_pending gate prefetch until settled.
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats_list_with_ids(1..=5));
        opened(&mut run, 1, fixture("history-direct.json"));
        assert_eq!(requests(&run.handle(prefetch_chats(vec![2]))), []);

        run.tick_at(Timing::default().contacts_poll);
        let effects = run.answer(CONTACTS, ready());
        assert_no_prefetch_requests(
            &effects,
            "paused while contacts_refresh_pending and reload_open",
        );
        let list_tag = run.list_tag();
        let reload_tag = run.tag(1, false);
        assert_eq!(
            requests(&run.answer(reload_tag, fixture("history-direct.json"))),
            []
        );
        let epoch =
            assert_prefetch_starts_for_chat(&run.answer(list_tag, chats_list_with_ids(1..=5)), 2);
        assert_eq!(epoch, 1);

        // Also test chats.list finishing before reload_open finishes.
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats_list_with_ids(1..=5));
        opened(&mut run, 1, fixture("history-direct.json"));
        run.handle(prefetch_chats(vec![2]));
        run.tick_at(Timing::default().contacts_poll);
        run.answer(CONTACTS, ready());
        let list_tag = run.list_tag();
        let reload_tag = run.tag(1, false);
        assert_no_prefetch_requests(
            &run.answer(list_tag, chats_list_with_ids(1..=5)),
            "paused while reload_open still in flight",
        );
        assert_prefetch_starts_for_chat(&run.answer(reload_tag, fixture("history-direct.json")), 2);
    }

    fn assert_prefetch_waits_for_open_paging_gates() {
        // Unloaded open chat (!open.loaded).
        let mut run = prefetch_ready(None, 1..=5);
        run.handle(open(1));
        assert_pauses_until(&mut run, |r| {
            r.answer(r.tag(1, false), fixture("history-direct.json"))
        });

        // loading_older.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, page_for_chat(1, 100..150));
        run.handle(Input::Action(Action::LoadOlder));
        assert_pauses_until(&mut run, |r| {
            r.answer(r.tag(1, true), page_for_chat(1, 50..100))
        });

        // loading_newer.
        let mut run = ready_with_messages_after();
        run.answer(run.list_tag(), chats_list_with_ids(1..=5));
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        run.handle(open_at(1, 50, anchor_at));
        run.answer(
            history_kind_tag(1, HistoryKind::Anchor, run.state.opened),
            json!({ "messages": [row_ts(50, anchor_at, "anchor")] }),
        );
        assert_pauses_until(&mut run, |r| {
            r.answer(
                Tag::After {
                    chat_id: 1,
                    open: r.state.opened,
                },
                json!({ "messages": [row_ts(51, anchor_at, "newer")], "next_rowid": 51, "has_more": true }),
            )
        });

        // anchor_retrying.
        let mut run = prefetch_ready(None, 1..=5);
        set_wall(&mut run, at_time("2026-06-01T12:30:00.000Z"));
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        let after_at = at_time("2026-06-02T12:00:00.000Z");
        run.handle(open_at(1, 50, anchor_at));
        let burst: Vec<Value> = (100..150)
            .map(|id| row_ts(id, after_at, "newer burst"))
            .collect();
        run.answer(
            history_kind_tag(1, HistoryKind::Anchor, run.state.opened),
            json!({ "messages": burst }),
        );
        assert_pauses_until(&mut run, |r| {
            r.answer(
                history_kind_tag(1, HistoryKind::AnchorRetry, r.state.opened),
                json!({ "messages": [row_ts(50, anchor_at, "anchor")] }),
            );
            let newer_fx = r.answer(
                history_kind_tag(1, HistoryKind::Newer, r.state.opened),
                json!({ "messages": [] }),
            );
            assert_no_prefetch_requests(&newer_fx, "paused while tail reload_open runs");
            r.answer(r.tag(1, false), fixture("history-direct.json"))
        });

        // open.stale (after overflow before reload_open answers).
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.handle(notify(&json!({
            "jsonrpc": "2.0", "method": "watch.overflow", "params": { "resume_after_rowid": 103 }
        })));
        assert_pauses_until(&mut run, |r| {
            r.answer(r.tag(1, false), fixture("history-direct.json"))
        });
    }

    #[test]
    fn prefetch_pauses_for_contacts_and_every_foreground_rpc() {
        assert_prefetch_waits_for_contacts_and_refresh();
        assert_prefetch_waits_for_open_paging_gates();

        // lists_waiting > 0.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.tick_at(Timing::default().chats_refresh);
        assert_pauses_until(&mut run, |r| {
            r.answer(r.list_tag(), chats_list_with_ids(1..=5))
        });

        // pending_open / chats_getting.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.handle(open(99));
        assert_pauses_until(&mut run, |r| r.refuse(r.get_tag(99)));

        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.handle(live(incoming(98, 900, "2026-12-09T13:00:00.000Z")));
        assert_pauses_until(&mut run, |r| r.refuse(r.get_tag(98)));

        // active_search.is_some().
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        let search_fx = run.handle(Input::Action(Action::SearchMessages {
            query: "lunch".to_owned(),
            chat_id: None,
        }));
        let [Tag::Search { seq }] = tags(&search_fx)[..] else {
            panic!("expected search tag: {search_fx:?}");
        };
        assert_pauses_until(&mut run, |r| {
            r.answer(Tag::Search { seq }, fixture("search-messages.json"))
        });

        // SendState::Sending in flight.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.handle(say("hello"));
        assert_pauses_until(&mut run, |r| {
            r.answer(send_tag(1), json!({ "ok": true, "id": 500 }))
        });

        // db_tries > 0 and db_retries non-empty.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.tick_at(Timing::default().chats_refresh);
        run.answer_error(run.list_tag(), rpc_error(DATABASE_UNAVAILABLE));
        assert_pauses_until(&mut run, |r| {
            let retry_fx =
                r.tick_at(Timing::default().chats_refresh + Timing::default().backoff_start);
            assert_no_prefetch_requests(&retry_fx, "db_tries > 0 blocks prefetch while retrying");
            r.answer(r.list_tag(), chats_list_with_ids(1..=5))
        });

        // blocked == true (both via LANE_BLOCKED and directly without active sends).
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.handle(say("first"));
        run.handle(say("second"));
        run.answer_error(send_tag(1), rpc_error(LANE_BLOCKED));
        assert_eq!(requests(&run.handle(prefetch_chats(vec![2]))), []);

        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        run.state.blocked = true;
        assert_pauses_until(&mut run, |r| {
            r.state.blocked = false;
            r.handle(Input::Tick)
        });
    }

    #[test]
    fn prefetch_adopts_in_flight_request_on_open_and_handles_leave_or_db_error() {
        // 1. Adopting in-flight prefetch on OpenChat emits 0 new RPCs and completes open + previews.
        let mut run = prefetch_ready(
            Some(PreviewSettings {
                prefetch_max_bytes: 10 * 1024 * 1024,
            }),
            1..=5,
        );
        opened(&mut run, 1, fixture("history-direct.json"));

        let effects = run.handle(prefetch_chats(vec![2]));
        let [Tag::Prefetch { chat_id: 2, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 2: {effects:?}");
        };

        let effects = run.handle(open(2));
        assert_eq!(
            requests(&effects),
            [],
            "opening chat 2 must adopt in-flight prefetch instead of sending duplicate RPC"
        );

        let photos_chat2 = rewrite_chat_id(fixture("history-photos.json"), 2);
        let effects = run.answer(Tag::Prefetch { chat_id: 2, epoch }, photos_chat2);
        let view = conversation(&effects).expect("adopted prefetch must emit conversation");
        assert_eq!(view.chat_id, 2);
        assert_eq!(ids(&view), [101, 102, 103, 104, 105]);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::ConvertPreview(_))),
            "adopted prefetch must schedule initial photo previews: {effects:?}"
        );

        // 2. Leave before arrival: adopt chat 3, switch back to chat 1, then chat 3 answers.
        let effects = run.handle(prefetch_chats(vec![3]));
        let [Tag::Prefetch { chat_id: 3, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 3: {effects:?}");
        };
        assert_eq!(requests(&run.handle(open(3))), []);
        let back_to_1 = run.handle(open(1));
        assert_eq!(conversation(&back_to_1).unwrap().chat_id, 1);

        let effects = run.answer(
            Tag::Prefetch { chat_id: 3, epoch },
            page_for_chat(3, 301..304),
        );
        assert!(
            !events(&effects)
                .iter()
                .any(|e| matches!(e, Event::Conversation(_))),
            "left adopted prefetch must not hijack open chat 1: {effects:?}"
        );
        let reopen_3 = run.handle(open(3));
        assert_eq!(
            requests(&reopen_3),
            [],
            "left prefetch must populate chat_cache"
        );
        let view3 = conversation(&reopen_3).unwrap();
        assert_eq!(view3.chat_id, 3);
        assert_eq!(ids(&view3), [301, 302, 303]);

        // 3. DATABASE_UNAVAILABLE on adopted prefetch emits notice and retries HistoryKind::Initial.
        run.handle(open(1));
        let effects = run.handle(prefetch_chats(vec![4]));
        let [Tag::Prefetch { chat_id: 4, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 4: {effects:?}");
        };
        assert_eq!(requests(&run.handle(open(4))), []);
        let open_gen = run.state.opened;
        let effects = run.answer_error(
            Tag::Prefetch { chat_id: 4, epoch },
            rpc_error(DATABASE_UNAVAILABLE),
        );
        assert!(
            events(&effects).contains(&&Event::Notice(Notice::DatabaseUnavailable)),
            "adopted prefetch DB error must notify user: {effects:?}"
        );
        let retry_fx = run.tick_at(Timing::default().backoff_start);
        assert_eq!(
            tags(&retry_fx),
            [Tag::History {
                chat_id: 4,
                kind: HistoryKind::Initial,
                open: open_gen
            }]
        );
    }

    #[test]
    fn prefetch_discards_dirty_in_flight_on_live_watch_event_and_refetches() {
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));

        // 1. Live new message marks in-flight prefetch dirty, discards stale reply, and refetches.
        let effects = run.handle(prefetch_chats(vec![2]));
        let [Tag::Prefetch { chat_id: 2, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 2: {effects:?}");
        };
        run.handle(live(incoming(2, 205, "2026-12-09T12:10:00.000Z")));

        let effects = run.answer(
            Tag::Prefetch { chat_id: 2, epoch },
            page_for_chat(2, 201..202),
        );
        assert!(
            run.state.chat_cache.get_mut(2).is_none(),
            "dirty prefetch must not cache stale snapshot"
        );
        assert_eq!(
            tags(&effects),
            [Tag::Prefetch { chat_id: 2, epoch }],
            "dirty prefetch must immediately re-fetch chat 2"
        );

        run.answer(
            Tag::Prefetch { chat_id: 2, epoch },
            page_for_chat(2, 201..206),
        );
        let effects = run.handle(open(2));
        assert_eq!(requests(&effects), []);
        assert_eq!(
            ids(&conversation(&effects).unwrap()),
            [201, 202, 203, 204, 205]
        );

        // 2. Live edit marks dirty AND opening an already-dirty prefetch does NOT adopt it.
        run.handle(open(1));
        let effects = run.handle(prefetch_chats(vec![3]));
        let [Tag::Prefetch { chat_id: 3, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 3: {effects:?}");
        };
        let mut edit_3 = incoming(3, 301, "2026-12-09T12:00:00.000Z");
        edit_3["guid"] = json!("M301");
        edit_3["type"] = json!("edited");
        edit_3["text"] = json!("edited live");
        edit_3["edited_at"] = json!("2026-12-09T12:25:00.000Z");
        run.handle(live(edit_3));

        let open_3_fx = run.handle(open(3));
        assert_eq!(
            tags(&open_3_fx),
            [Tag::History {
                chat_id: 3,
                kind: HistoryKind::Initial,
                open: run.state.opened
            }],
            "opening chat 3 while its prefetch is already dirty must send a fresh HistoryKind::Initial"
        );
        // Late dirty prefetch answer must neither hijack nor cache over the open chat.
        run.answer(
            Tag::Prefetch { chat_id: 3, epoch },
            page_for_chat(3, 301..303),
        );
        run.answer(run.tag(3, false), page_for_chat(3, 301..304));

        // 3. Live reaction marks dirty and triggers refetch on answer.
        run.handle(open(1));
        let effects = run.handle(prefetch_chats(vec![4]));
        let [Tag::Prefetch { chat_id: 4, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 4: {effects:?}");
        };
        let mut react_4 = fixture("notify-reaction.json");
        react_4["params"]["message"]["chat_id"] = json!(4);
        run.handle(notify(&react_4));
        let effects = run.answer(
            Tag::Prefetch { chat_id: 4, epoch },
            page_for_chat(4, 401..402),
        );
        assert!(run.state.chat_cache.get_mut(4).is_none());
        assert_eq!(tags(&effects), [Tag::Prefetch { chat_id: 4, epoch }]);
    }

    #[test]
    fn prefetch_errors_are_silent_never_loop_and_recover_after_chats_list_or_epoch() {
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));

        let effects = run.handle(prefetch_chats(vec![2, 3, 4]));
        let [Tag::Prefetch { chat_id: 2, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 2: {effects:?}");
        };

        // DATABASE_UNAVAILABLE on unadopted prefetch is silent and advances to chat 3.
        let effects = run.answer_error(
            Tag::Prefetch { chat_id: 2, epoch },
            rpc_error(DATABASE_UNAVAILABLE),
        );
        assert!(
            !events(&effects)
                .iter()
                .any(|e| matches!(e, Event::Notice(Notice::DatabaseUnavailable))),
            "background prefetch DB error must not emit notice: {effects:?}"
        );
        assert_eq!(run.state.db_retries, []);
        assert_eq!(run.state.db_tries, 0);
        assert_eq!(tags(&effects), [Tag::Prefetch { chat_id: 3, epoch }]);

        // Input::RequestFailed on chat 3 does not loop and advances to chat 4.
        let effects = run.handle(Input::RequestFailed {
            tag: Tag::Prefetch { chat_id: 3, epoch },
            error: LinkError::Closed,
        });
        assert_eq!(tags(&effects), [Tag::Prefetch { chat_id: 4, epoch }]);

        // Malformed JSON on chat 4 does not loop when idle.
        let effects = run.answer(
            Tag::Prefetch { chat_id: 4, epoch },
            json!({ "unexpected": true }),
        );
        assert_eq!(requests(&effects), []);
        assert_eq!(requests(&run.tick_at(secs(1))), []);

        // Successful chats.list refresh clears failed set and resumes from chat 2.
        run.tick_at(Timing::default().chats_refresh);
        let effects = run.answer(run.list_tag(), chats_list_with_ids(1..=5));
        assert_eq!(tags(&effects), [Tag::Prefetch { chat_id: 2, epoch }]);

        // Fail chat 2 again, then overflow (epoch bump) clears failed set too.
        run.answer_error(
            Tag::Prefetch { chat_id: 2, epoch },
            rpc_error(DATABASE_UNAVAILABLE),
        );
        run.handle(notify(&json!({
            "jsonrpc": "2.0",
            "method": "watch.overflow",
            "params": { "resume_after_rowid": 103 }
        })));
        let effects = run.answer(run.tag(1, false), fixture("history-direct.json"));
        let [
            Tag::Prefetch {
                chat_id: 2,
                epoch: new_epoch,
            },
        ] = tags(&effects)[..]
        else {
            panic!("expected epoch-cleared retry for chat 2: {effects:?}");
        };
        assert_ne!(new_epoch, epoch);
    }

    fn assert_invalidation_discards_old_epoch_and_resumes(
        mut run: Run,
        epoch0: u64,
        invalidate: impl FnOnce(&mut Run),
        settle: impl FnOnce(&mut Run) -> Vec<Effect>,
    ) {
        invalidate(&mut run);
        let late = run.answer(
            Tag::Prefetch {
                chat_id: 2,
                epoch: epoch0,
            },
            page_for_chat(2, 201..203),
        );
        assert_eq!(requests(&late), []);
        assert!(run.state.chat_cache.get_mut(2).is_none());
        let resumed = settle(&mut run);
        let epoch1 = assert_prefetch_starts_for_chat(&resumed, 2);
        assert_ne!(epoch1, epoch0);
    }

    #[test]
    fn prefetch_invalidates_and_resumes_after_overflow_reconnect_and_contacts_ready() {
        // 1. watch.overflow.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        let epoch0 = assert_prefetch_starts_for_chat(&run.handle(prefetch_chats(vec![2])), 2);
        assert_invalidation_discards_old_epoch_and_resumes(
            run,
            epoch0,
            |r| {
                r.handle(notify(&json!({
                    "jsonrpc": "2.0",
                    "method": "watch.overflow",
                    "params": { "resume_after_rowid": 103 }
                })));
            },
            |r| r.answer(r.tag(1, false), fixture("history-direct.json")),
        );

        // 2. Link drop + reconnect.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        let epoch0 = assert_prefetch_starts_for_chat(&run.handle(prefetch_chats(vec![2])), 2);
        assert_invalidation_discards_old_epoch_and_resumes(
            run,
            epoch0,
            |r| {
                r.handle(ended());
                r.tick_at(Timing::default().backoff_start);
                link_up(r);
            },
            |r| {
                r.answer(r.tag(1, false), fixture("history-direct.json"));
                r.answer(r.list_tag(), chats_list_with_ids(1..=5))
            },
        );

        // 3. Contacts::Ready (even via late poll after Contacts::GaveUp).
        let mut run = Run::new();
        run.connect(pending());
        run.answer(run.list_tag(), chats_list_with_ids(1..=5));
        opened(&mut run, 1, fixture("history-direct.json"));
        run.handle(prefetch_chats(vec![2]));
        for s in (2..60).step_by(2) {
            let fx = run.tick_at(secs(s));
            if tags(&fx).contains(&CONTACTS) && s < 58 {
                run.answer(CONTACTS, pending());
            }
        }
        let gave_up_fx = run.tick_at(Timing::default().contacts_give_up);
        assert_no_prefetch_requests(&gave_up_fx, "paused while 60s chats.list is in flight");
        let epoch0 = assert_prefetch_starts_for_chat(
            &run.answer(run.list_tag(), chats_list_with_ids(1..=5)),
            2,
        );
        assert_invalidation_discards_old_epoch_and_resumes(
            run,
            epoch0,
            |r| {
                r.answer(CONTACTS, ready());
            },
            |r| {
                r.answer(r.tag(1, false), fixture("history-direct.json"));
                r.answer(r.list_tag(), chats_list_with_ids(1..=5))
            },
        );
    }

    #[test]
    fn prefetch_never_evicts_user_visited_chats_from_full_cache() {
        // 1. 20 user-visited chats (1..=20) cached, chat 21 open: prefetching chat 22 must not run.
        let mut run = prefetch_ready(None, 1..=23);
        for cid in 1..=21 {
            opened(&mut run, cid, page_for_chat(cid, 1..3));
        }
        let effects = run.handle(prefetch_chats(vec![22]));
        assert_eq!(requests(&effects), []);
        for cid in 1..=20 {
            assert!(
                run.state.chat_cache.get_mut(cid).is_some(),
                "user-visited chat {cid} must remain cached"
            );
        }
        assert_eq!(requests(&run.handle(open(1))), []);

        // 2. 19 user-visited chats (1..=19) + 1 older prefetched chat (22), chat 21 open:
        // prefetching chat 23 evicts older prefetched chat 22 and keeps all 19 user-visited chats.
        let mut run = prefetch_ready(None, 1..=23);
        for cid in 1..=19 {
            opened(&mut run, cid, page_for_chat(cid, 1..3));
        }
        opened(&mut run, 21, page_for_chat(21, 1..3));

        let effects = run.handle(prefetch_chats(vec![22]));
        let [Tag::Prefetch { chat_id: 22, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 22: {effects:?}");
        };
        run.answer(
            Tag::Prefetch { chat_id: 22, epoch },
            page_for_chat(22, 1..3),
        );
        assert!(run.state.chat_cache.get_mut(22).is_some());

        let effects = run.handle(prefetch_chats(vec![23]));
        let [Tag::Prefetch { chat_id: 23, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 23: {effects:?}");
        };
        run.answer(
            Tag::Prefetch { chat_id: 23, epoch },
            page_for_chat(23, 1..3),
        );
        assert!(
            run.state.chat_cache.get_mut(22).is_none(),
            "older prefetched chat 22 must be evicted to make room for chat 23"
        );
        assert!(
            run.state.chat_cache.get_mut(23).is_some(),
            "chat 23 must be cached"
        );
        for cid in 1..=19 {
            assert!(
                run.state.chat_cache.get_mut(cid).is_some(),
                "user-visited chat {cid} must remain cached"
            );
        }
        assert_eq!(requests(&run.handle(open(23))), []);
        assert_eq!(requests(&run.handle(open(1))), []);

        // 3. 18 user-visited chats (1..=18) + 2 prefetched chats (22 older, 23 newer), chat 21
        // open: opening chat 24 stashes user-visited chat 21 and evicts the oldest prefetched
        // entry (22) while retaining the newer prefetched entry (23) and all user-visited chats.
        let mut run = prefetch_ready(None, 1..=25);
        for cid in 1..=18 {
            opened(&mut run, cid, page_for_chat(cid, 1..3));
        }
        opened(&mut run, 21, page_for_chat(21, 1..3));

        for cid in [22, 23] {
            let effects = run.handle(prefetch_chats(vec![cid]));
            let [Tag::Prefetch { chat_id, epoch }] = tags(&effects)[..] else {
                panic!("expected prefetch for chat {cid}: {effects:?}");
            };
            assert_eq!(chat_id, cid);
            run.answer(Tag::Prefetch { chat_id, epoch }, page_for_chat(cid, 1..3));
        }

        opened(&mut run, 24, page_for_chat(24, 1..3));
        assert!(
            run.state.chat_cache.get_mut(22).is_none(),
            "oldest prefetched chat 22 must be evicted when stashing user-visited chat 21"
        );
        assert!(
            run.state.chat_cache.get_mut(23).is_some(),
            "newer prefetched chat 23 must remain cached"
        );
        for cid in (1..=18).chain(std::iter::once(21)) {
            assert!(
                run.state.chat_cache.get_mut(cid).is_some(),
                "user-visited chat {cid} must remain cached"
            );
        }
    }

    #[test]
    fn prefetch_ok_resets_db_tries_and_recovers_after_prior_db_error() {
        // 1. Unadopted non-stale Tag::Prefetch Ok resets db_tries after a prior DATABASE_UNAVAILABLE
        // on chats.list, so a later non-DB failure on the queued ChatsList retry does not stall.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));

        let effects = run.handle(prefetch_chats(vec![2, 3]));
        let [Tag::Prefetch { chat_id: 2, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 2: {effects:?}");
        };

        run.tick_at(Timing::default().chats_refresh);
        run.answer_error(run.list_tag(), rpc_error(DATABASE_UNAVAILABLE));
        assert_eq!(run.state.db_tries, 1);

        run.answer(
            Tag::Prefetch { chat_id: 2, epoch },
            page_for_chat(2, 201..203),
        );
        assert_eq!(
            run.state.db_tries, 0,
            "non-stale unadopted prefetch Ok must reset db_tries"
        );

        run.tick_at(Timing::default().chats_refresh + Timing::default().backoff_start);
        let effects = run.answer_error(run.list_tag(), rpc_error(-32000));
        assert_eq!(run.state.db_retries, []);
        assert_eq!(
            tags(&effects),
            [Tag::Prefetch { chat_id: 3, epoch }],
            "prefetching must resume once db_retries drains and db_tries is 0"
        );

        // 2. Adopted non-stale Tag::Prefetch Ok also resets db_tries.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));

        let effects = run.handle(prefetch_chats(vec![2]));
        let [Tag::Prefetch { chat_id: 2, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 2: {effects:?}");
        };
        assert_eq!(requests(&run.handle(open(2))), []);

        run.tick_at(Timing::default().chats_refresh);
        run.answer_error(run.list_tag(), rpc_error(DATABASE_UNAVAILABLE));
        assert_eq!(run.state.db_tries, 1);

        run.answer(
            Tag::Prefetch { chat_id: 2, epoch },
            page_for_chat(2, 201..203),
        );
        assert_eq!(
            run.state.db_tries, 0,
            "non-stale adopted prefetch Ok must reset db_tries"
        );

        run.tick_at(Timing::default().chats_refresh + Timing::default().backoff_start);
        run.answer_error(run.list_tag(), rpc_error(-32000));
        let effects = run.handle(prefetch_chats(vec![3]));
        assert_eq!(tags(&effects), [Tag::Prefetch { chat_id: 3, epoch }]);

        // 3. Stale Tag::Prefetch Ok does not reset db_tries.
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));
        let effects = run.handle(prefetch_chats(vec![2]));
        let [
            Tag::Prefetch {
                chat_id: 2,
                epoch: old_epoch,
            },
        ] = tags(&effects)[..]
        else {
            panic!("expected prefetch for chat 2: {effects:?}");
        };
        run.state.prefetch_epoch = old_epoch.wrapping_add(1);
        run.state.prefetch_in_flight = None;
        run.tick_at(Timing::default().chats_refresh);
        run.answer_error(run.list_tag(), rpc_error(DATABASE_UNAVAILABLE));
        assert_eq!(run.state.db_tries, 1);

        run.answer(
            Tag::Prefetch {
                chat_id: 2,
                epoch: old_epoch,
            },
            page_for_chat(2, 201..203),
        );
        assert_eq!(
            run.state.db_tries, 1,
            "stale prefetch Ok must not clear db_tries"
        );
    }

    #[test]
    fn late_prefetch_does_not_overwrite_existing_user_visited_chat_cache_entry() {
        let mut run = prefetch_ready(None, 1..=5);
        opened(&mut run, 1, fixture("history-direct.json"));

        let effects = run.handle(prefetch_chats(vec![2]));
        let [Tag::Prefetch { chat_id: 2, epoch }] = tags(&effects)[..] else {
            panic!("expected prefetch for chat 2: {effects:?}");
        };

        // Open chat 2 via anchor, jump to latest, and leave so a user-visited entry is stashed.
        let anchor_at = at_time("2026-06-01T12:00:00.000Z");
        run.handle(open_at(2, 150, anchor_at));
        run.answer(
            history_kind_tag(2, HistoryKind::Anchor, run.state.opened),
            json!({ "messages": [row_ts(150, anchor_at, "anchor")] }),
        );
        run.handle(Input::Action(Action::JumpToLatest));
        run.answer(run.tag(2, false), page_for_chat(2, 201..206));
        run.handle(open(1));

        // Late non-dirty prefetch reply must not overwrite the user-visited ChatCache entry.
        run.answer(
            Tag::Prefetch { chat_id: 2, epoch },
            page_for_chat(2, 201..203),
        );
        let cached = run
            .state
            .chat_cache
            .get_mut(2)
            .expect("user-visited chat 2 must remain cached");
        assert!(
            !cached.prefetched,
            "user-visited cache entry must not be replaced by a prefetched entry"
        );
        let reopen_fx = run.handle(open(2));
        assert_eq!(requests(&reopen_fx), []);
        let view = conversation(&reopen_fx).expect("reopen cached chat 2");
        assert_eq!(ids(&view), [201, 202, 203, 204, 205]);
    }

    fn ready_with_send_status() -> Value {
        let mut status = ready();
        status["methods"]
            .as_array_mut()
            .unwrap()
            .push(Value::from("message.send_status"));
        status
    }

    fn send_status_run(wall_base: &str) -> Run {
        let mut run = Run::new();
        run.wall_base = at_time(wall_base);
        run.connect(ready_with_send_status());
        run.answer(run.list_tag(), chats());
        run
    }

    fn outgoing_row(chat_id: i64, id: i64, guid: &str, created_at: &str) -> Value {
        json!({
            "id": id,
            "chat_id": chat_id,
            "guid": guid,
            "is_from_me": true,
            "text": format!("out {id}"),
            "created_at": created_at,
        })
    }

    fn send_status_tag(effects: &[Effect]) -> Option<Tag> {
        tags(effects)
            .into_iter()
            .find(|t| matches!(t, Tag::SendStatus { .. }))
    }

    #[test]
    fn send_status_normalization_precedence() {
        let delivered_ts = at_time("2026-12-12T12:00:05Z");
        let read_ts = at_time("2026-12-12T12:01:00Z");
        let norm = |payload: Value| {
            normalize_delivery(&serde_json::from_value::<SendStatusResult>(payload).unwrap())
        };

        // 1. Failed via send_state or non-zero error beats Read, SentAsSms, and Delivered.
        assert_eq!(
            norm(json!({
                "ok": true, "send_state": "failed", "delivered_at": "2026-12-12T12:00:05Z",
                "status_fields": {"is_delivered": true, "date_read": "2026-12-12T12:01:00Z", "was_downgraded": true, "error": 0}
            })),
            Some(DeliveryStatus::Failed)
        );
        assert_eq!(
            norm(json!({
                "ok": true, "send_state": "delivered",
                "status_fields": {"is_delivered": true, "date_read": "2026-12-12T12:01:00Z", "was_downgraded": true, "error": 22}
            })),
            Some(DeliveryStatus::Failed)
        );

        // 2. Read beats SentAsSms and Delivered.
        assert_eq!(
            norm(json!({
                "ok": true, "send_state": "delivered", "delivered_at": "2026-12-12T12:00:05Z",
                "status_fields": {"is_delivered": true, "date_delivered": "2026-12-12T12:00:05Z", "date_read": "2026-12-12T12:01:00Z", "was_downgraded": true, "error": 0}
            })),
            Some(DeliveryStatus::Read { at: Some(read_ts) })
        );

        // 3. SentAsSms beats Delivered when date_read is absent.
        assert_eq!(
            norm(json!({
                "ok": true, "send_state": "delivered", "delivered_at": "2026-12-12T12:00:05Z",
                "status_fields": {"is_delivered": true, "was_downgraded": true, "error": 0}
            })),
            Some(DeliveryStatus::SentAsSms)
        );

        // 4. Delivered via send_state, is_delivered, delivered_at, or date_delivered.
        assert_eq!(
            norm(json!({
                "ok": true, "send_state": "delivered", "delivered_at": "2026-12-12T12:00:05Z",
                "status_fields": {"is_delivered": true, "error": 0}
            })),
            Some(DeliveryStatus::Delivered {
                at: Some(delivered_ts)
            })
        );
        assert_eq!(
            norm(json!({
                "ok": true, "send_state": "sent",
                "status_fields": {"is_delivered": false, "date_delivered": "2026-12-12T12:00:05Z", "error": 0}
            })),
            Some(DeliveryStatus::Delivered {
                at: Some(delivered_ts)
            })
        );
        assert_eq!(
            norm(json!({
                "ok": true, "send_state": "sent",
                "status_fields": {"is_delivered": true, "error": 0}
            })),
            Some(DeliveryStatus::Delivered { at: None })
        );

        // 5. Pending, sent, or null status_fields normalize to None.
        for payload in [
            json!({"ok": true, "send_state": "pending", "service": null, "status_fields": null}),
            json!({"ok": true, "send_state": "sent", "status_fields": {"is_sent": true, "is_delivered": false, "error": 0}}),
        ] {
            assert_eq!(norm(payload), None);
        }
    }

    #[test]
    fn send_status_queries_only_latest_non_unsent_outgoing_on_live_tail() {
        let mut run = send_status_run("2026-12-12T12:01:00Z");
        run.handle(open(1));
        let mut unsent_row = outgoing_row(1, 13, "MSG-13", "2026-12-12T12:00:30Z");
        unsent_row["unsent_at"] = Value::from("2026-12-12T12:00:40Z");
        let effects = run.answer(
            run.tag(1, false),
            json!({
                "messages": [
                    outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:00Z"),
                    outgoing_row(1, 11, "MSG-11", "2026-12-12T12:00:10Z"),
                    incoming(1, 12, "2026-12-12T12:00:20Z"),
                    unsent_row,
                ]
            }),
        );
        // Exact params {"guid": "MSG-11"} — skips the newer unsent row MSG-13 and older MSG-10.
        assert_eq!(
            requests(&effects),
            [("message.send_status", Some(json!({"guid": "MSG-11"})))]
        );
        let tag = send_status_tag(&effects).expect("send_status tag");
        let answered = run.answer(
            tag,
            json!({
                "ok": true,
                "guid": "MSG-11",
                "send_state": "delivered",
                "delivered_at": "2026-12-12T12:00:12Z",
                "status_fields": {"is_delivered": true, "error": 0}
            }),
        );
        let view = conversation(&answered).expect("conversation updated with delivery");
        let deliveries: Vec<(MessageKey, Option<DeliveryStatus>)> =
            view.messages.iter().map(|m| (m.key, m.delivery)).collect();
        assert_eq!(
            deliveries,
            [
                (MessageKey::Row(10), None),
                (
                    MessageKey::Row(11),
                    Some(DeliveryStatus::Delivered {
                        at: Some(at_time("2026-12-12T12:00:12Z"))
                    })
                ),
                (MessageKey::Row(12), None),
                (MessageKey::Row(13), None),
            ]
        );

        // Sending a newer local Outgoing message clears delivery from the older stored row.
        let send_fx = run.handle(Input::Action(Action::SendText {
            text: "follow-up".to_owned(),
        }));
        let view = conversation(&send_fx).expect("conversation after local send");
        assert!(
            view.messages.iter().all(|m| m.delivery.is_none()),
            "older delivery must clear while local outgoing send is present: {:?}",
            view.messages
        );

        // Once the new outgoing send settles and lands via watch, it immediately queries the new GUID.
        run.answer(
            Tag::Send { local: 1 },
            json!({"ok": true, "id": 14, "guid": "MSG-14"}),
        );
        let live_fx = run.handle(live(outgoing_row(1, 14, "MSG-14", "2026-12-12T12:01:01Z")));
        assert_eq!(
            requests(&live_fx),
            [("message.send_status", Some(json!({"guid": "MSG-14"})))]
        );

        // Detached historical anchor (`open.has_newer`) never queries or attaches delivery.
        let anchor_at = at_time("2026-12-12T11:00:00Z");
        run.handle(open_at(2, 50, anchor_at));
        let anchor_fx = run.answer(
            history_kind_tag(2, HistoryKind::Anchor, run.state.opened),
            json!({
                "messages": [outgoing_row(2, 50, "MSG-50", "2026-12-12T11:00:00Z")]
            }),
        );
        assert!(
            !requests(&anchor_fx)
                .iter()
                .any(|(m, _)| *m == "message.send_status"),
            "detached history must not poll send_status: {anchor_fx:?}"
        );
        let anchor_view = conversation(&anchor_fx).expect("anchor conversation");
        assert!(anchor_view.has_newer);
        assert_eq!(anchor_view.messages[0].delivery, None);
    }

    #[test]
    fn send_status_skips_when_method_unsupported_and_ignores_errors() {
        // Older imsg without "message.send_status" in status.methods issues zero status RPCs.
        let mut old_run = ready_run();
        old_run.handle(open(1));
        let fx = old_run.answer(
            old_run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:00Z")]}),
        );
        assert!(requests(&fx).is_empty(), "unexpected requests: {fx:?}");

        // RPC errors (-32002 database unavailable and -32603 internal error) are silent and back off.
        let mut run = send_status_run("2026-12-12T12:01:00Z");
        run.handle(open(1));
        let fx = run.answer(
            run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:30Z")]}),
        );
        let tag1 = send_status_tag(&fx).expect("initial send_status");

        let err1 = run.answer_error(tag1, rpc_error(DATABASE_UNAVAILABLE));
        assert!(
            !events(&err1)
                .iter()
                .any(|e| matches!(e, Event::Notice(Notice::DatabaseUnavailable))),
            "send_status -32002 must not emit DatabaseUnavailable: {err1:?}"
        );
        assert_eq!(run.state.db_tries, 0);
        // No tight retry before send_status_fast elapses.
        assert_eq!(requests(&run.tick_at(secs(4))), []);
        let retry_fx = run.tick_at(secs(5));
        assert_eq!(
            requests(&retry_fx),
            [("message.send_status", Some(json!({"guid": "MSG-10"})))]
        );
        let tag2 = send_status_tag(&retry_fx).expect("retry send_status");

        let err2 = run.answer_error(tag2, rpc_error(-32603));
        assert!(events(&err2).is_empty(), "unexpected events: {err2:?}");
        assert_eq!(requests(&run.tick_at(secs(9))), []);
        let retry2 = run.tick_at(secs(10));
        assert_eq!(
            requests(&retry2),
            [("message.send_status", Some(json!({"guid": "MSG-10"})))]
        );
    }

    #[test]
    fn send_status_drops_stale_response_after_chat_switch_or_newer_send() {
        let mut run = send_status_run("2026-12-12T12:01:00Z");
        run.handle(open(1));
        let fx1 = run.answer(
            run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:30Z")]}),
        );
        let stale_chat1_tag = send_status_tag(&fx1).expect("chat 1 send_status");

        // Switch to chat 2 while chat 1's send_status is still in flight.
        run.handle(open(2));
        let fx2 = run.answer(
            run.tag(2, false),
            json!({"messages": [outgoing_row(2, 20, "MSG-20", "2026-12-12T12:00:40Z")]}),
        );
        // Single in-flight invariant: chat 2 waits for chat 1's in-flight status RPC to finish.
        assert!(
            send_status_tag(&fx2).is_none(),
            "at most 1 send_status RPC may be in flight"
        );

        // Late Read response for chat 1 is discarded, never stamps chat 2, and immediately starts chat 2's check.
        let late_fx = run.answer(
            stale_chat1_tag,
            json!({
                "ok": true,
                "guid": "MSG-10",
                "send_state": "delivered",
                "status_fields": {
                    "is_delivered": true,
                    "date_read": "2026-12-12T12:00:50Z",
                    "error": 0
                }
            }),
        );
        assert_eq!(
            requests(&late_fx),
            [("message.send_status", Some(json!({"guid": "MSG-20"})))]
        );
        assert!(conversation(&late_fx).is_none());
        let chat2_tag = send_status_tag(&late_fx).expect("chat 2 send_status");

        // Now a newer outgoing message lands in chat 2 before MSG-20's response returns.
        let live_fx = run.handle(live(outgoing_row(2, 21, "MSG-21", "2026-12-12T12:01:05Z")));
        assert!(send_status_tag(&live_fx).is_none());

        // Late Read response for superseded MSG-20 must be discarded and trigger MSG-21's check.
        let stale_guid_fx = run.answer(
            chat2_tag,
            json!({
                "ok": true,
                "guid": "MSG-20",
                "send_state": "delivered",
                "status_fields": {
                    "is_delivered": true,
                    "date_read": "2026-12-12T12:01:00Z",
                    "error": 0
                }
            }),
        );
        assert!(conversation(&stale_guid_fx).is_none());
        assert_eq!(
            requests(&stale_guid_fx),
            [("message.send_status", Some(json!({"guid": "MSG-21"})))]
        );
    }

    #[test]
    fn send_status_polling_cadence_and_terminal_stop() {
        // 1. Recent message (< 2 min old): polls at send_status_fast (5 s), stops on Read.
        let mut run = send_status_run("2026-12-12T12:00:10Z");
        run.handle(open(1));
        let fx = run.answer(
            run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:00Z")]}),
        );
        let tag = send_status_tag(&fx).expect("initial fast poll");
        run.answer(
            tag,
            json!({
                "ok": true,
                "send_state": "delivered",
                "status_fields": {"is_delivered": true, "error": 0}
            }),
        );
        assert_eq!(requests(&run.tick_at(secs(4))), []);
        let fast_fx = run.tick_at(secs(5));
        let tag2 = send_status_tag(&fast_fx).expect("fast tick at 5s");

        // Terminal Read stops polling completely.
        run.answer(
            tag2,
            json!({
                "ok": true,
                "send_state": "delivered",
                "status_fields": {
                    "is_delivered": true,
                    "date_read": "2026-12-12T12:00:14Z",
                    "error": 0
                }
            }),
        );
        assert!(
            !requests(&run.tick_at(secs(55)))
                .iter()
                .any(|(m, _)| *m == "message.send_status")
        );

        // 2. Medium-age message (between 2 min and 24 h): polls at send_status_slow (30 s), stops on SentAsSms and Failed.
        for terminal_payload in [
            json!({"ok": true, "send_state": "sent", "status_fields": {"was_downgraded": true, "error": 0}}),
            json!({"ok": true, "send_state": "failed", "status_fields": {"error": 22}}),
        ] {
            let mut run = send_status_run("2026-12-12T12:10:00Z");
            run.handle(open(1));
            let fx = run.answer(
                run.tag(1, false),
                json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:00Z")]}),
            );
            let tag = send_status_tag(&fx).expect("initial medium poll");
            run.answer(
                tag,
                json!({"ok": true, "send_state": "pending", "status_fields": null}),
            );
            assert_eq!(requests(&run.tick_at(secs(29))), []);
            let slow_fx = run.tick_at(secs(30));
            let tag2 = send_status_tag(&slow_fx).expect("slow tick at 30s");
            run.answer(tag2, terminal_payload);
            assert!(
                !requests(&run.tick_at(secs(59)))
                    .iter()
                    .any(|(m, _)| *m == "message.send_status")
            );
        }

        // 3. Message older than 24 h: checked once on open only, no ongoing polling.
        let mut old_run = send_status_run("2026-12-14T12:00:00Z");
        old_run.handle(open(1));
        let fx = old_run.answer(
            old_run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:00Z")]}),
        );
        let tag = send_status_tag(&fx).expect("single check on open for >24h msg");
        old_run.answer(
            tag,
            json!({"ok": true, "send_state": "delivered", "status_fields": {"is_delivered": true, "error": 0}}),
        );
        assert!(
            !requests(&old_run.tick_at(secs(55)))
                .iter()
                .any(|(m, _)| *m == "message.send_status")
        );
    }

    #[test]
    fn send_status_cache_shows_last_known_on_reopen_and_clears_on_reconnect() {
        let mut run = send_status_run("2026-12-12T12:01:00Z");
        run.handle(open(1));
        let fx = run.answer(
            run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:30Z")]}),
        );
        let tag = send_status_tag(&fx).expect("initial poll");
        run.answer(
            tag,
            json!({
                "ok": true,
                "send_state": "delivered",
                "delivered_at": "2026-12-12T12:00:32Z",
                "status_fields": {"is_delivered": true, "error": 0}
            }),
        );

        // Switch away to chat 2 and back to chat 1 (served from ChatCache).
        run.handle(open(2));
        run.answer(
            run.tag(2, false),
            json!({"messages": [incoming(2, 20, "2026-12-12T12:00:00Z")]}),
        );
        let reopen_fx = run.handle(open(1));
        // Displays cached Delivered immediately AND triggers one refresh.
        let view = conversation(&reopen_fx).expect("cached chat 1 view");
        assert_eq!(
            view.messages[0].delivery,
            Some(DeliveryStatus::Delivered {
                at: Some(at_time("2026-12-12T12:00:32Z"))
            })
        );
        assert_eq!(
            requests(&reopen_fx),
            [("message.send_status", Some(json!({"guid": "MSG-10"})))]
        );

        // Dropping the link clears the cache and in-flight state.
        run.handle(ended());
        assert!(run.state.send_status_in_flight.is_none());
        assert!(!run.state.has_send_status);
        assert!(run.state.delivery_cache.get(1, "MSG-10").is_none());

        // Cache stays bounded at DELIVERY_CACHE_CAPACITY (evicting oldest entries first).
        for i in 0..=DELIVERY_CACHE_CAPACITY {
            run.state.delivery_cache.insert(
                1,
                format!("MSG-{i}"),
                DeliveryStatus::Delivered { at: None },
            );
        }
        assert!(run.state.delivery_cache.get(1, "MSG-0").is_none());
        assert_eq!(
            run.state
                .delivery_cache
                .get(1, &format!("MSG-{DELIVERY_CACHE_CAPACITY}")),
            Some(DeliveryStatus::Delivered { at: None })
        );
    }

    #[test]
    fn send_status_gates_background_prefetch() {
        let mut run = send_status_run("2026-12-12T12:01:00Z");
        run.handle(open(1));
        // Queue prefetch target while chat 1 is still loading so prefetch waits for idle.
        let queued_fx = run.handle(prefetch_chats(vec![2]));
        assert_eq!(tags(&queued_fx), []);

        let fx = run.answer(
            run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:30Z")]}),
        );
        let tag = send_status_tag(&fx).expect("send_status starts first");
        assert!(
            !tags(&fx).iter().any(|t| matches!(t, Tag::Prefetch { .. })),
            "prefetch must not start while send_status is in flight: {fx:?}"
        );
        assert!(!run.state.can_prefetch());

        let after_fx = run.answer(
            tag,
            json!({"ok": true, "send_state": "delivered", "status_fields": {"is_delivered": true, "error": 0}}),
        );
        assert!(
            tags(&after_fx)
                .iter()
                .any(|t| matches!(t, Tag::Prefetch { chat_id: 2, .. })),
            "prefetch should resume once send_status finishes: {after_fx:?}"
        );

        // RequestFailed clears in-flight status silently and backs off to the next scheduled tick.
        let retry_fx = run.tick_at(secs(5));
        let retry_tag = send_status_tag(&retry_fx).expect("scheduled retry");
        run.handle(Input::RequestFailed {
            tag: retry_tag,
            error: LinkError::Busy,
        });
        assert!(run.state.send_status_in_flight.is_none());
        assert_eq!(requests(&run.tick_at(secs(9))), []);
        assert!(send_status_tag(&run.tick_at(secs(10))).is_some());
    }

    #[test]
    fn send_status_survives_earlier_failed_local_send_and_suppresses_newer_or_active() {
        let mut run = send_status_run("2026-12-12T12:00:30Z");
        run.handle(open(1));
        run.answer(
            run.tag(1, false),
            json!({"messages": [outgoing_row(1, 10, "MSG-10", "2026-12-12T12:00:00Z")]}),
        );
        // Drain initial MSG-10 status check.
        let init_tag = Tag::SendStatus {
            chat_id: 1,
            open: run.state.opened,
            seq: run.state.send_status_seq,
        };
        run.answer(
            init_tag,
            json!({"ok": true, "send_state": "delivered", "status_fields": {"is_delivered": true, "error": 0}}),
        );

        // Send fails with a retry-safe error -> leaves a NotSent row at 12:00:30Z in `sends`.
        // Because it is newer than MSG-10 (12:00:00Z), MSG-10's receipt is suppressed.
        run.handle(Input::Action(Action::SendText {
            text: "failed attempt".to_owned(),
        }));
        let err_fx = run.answer_error(
            Tag::Send { local: 1 },
            RpcError {
                code: -32000,
                message: "synthetic failure".to_owned(),
                data: Some(json!({"retry_safe": true})),
            },
        );
        if let Some(view) = conversation(&err_fx) {
            assert!(
                view.messages
                    .iter()
                    .all(|m| m.key != MessageKey::Row(10) || m.delivery.is_none()),
                "NotSent newer than latest stored row must suppress its receipt"
            );
        }

        // Later at 12:01:00Z, a new outgoing message succeeds and lands as MSG-11.
        // The earlier NotSent row at 12:00:30Z must NOT disable receipts for MSG-11.
        run.at = secs(30);
        run.handle(Input::Action(Action::SendText {
            text: "second try".to_owned(),
        }));
        run.answer(
            Tag::Send { local: 2 },
            json!({"ok": true, "id": 11, "guid": "MSG-11"}),
        );
        let live_fx = run.handle(live(outgoing_row(1, 11, "MSG-11", "2026-12-12T12:01:00Z")));
        assert_eq!(
            requests(&live_fx),
            [("message.send_status", Some(json!({"guid": "MSG-11"})))]
        );
        let msg11_tag = send_status_tag(&live_fx).expect("MSG-11 send_status tag");
        let delivered_fx = run.answer(
            msg11_tag,
            json!({
                "ok": true,
                "send_state": "delivered",
                "delivered_at": "2026-12-12T12:01:02Z",
                "status_fields": {"is_delivered": true, "error": 0}
            }),
        );
        let view = conversation(&delivered_fx).expect("conversation with MSG-11 receipt");
        let msg11 = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Row(11))
            .expect("MSG-11");
        assert_eq!(
            msg11.delivery,
            Some(DeliveryStatus::Delivered {
                at: Some(at_time("2026-12-12T12:01:02Z"))
            })
        );

        // An active Sending/Sent local row suppresses receipts even if its local clock timestamp
        // is earlier than the stored row's timestamp (client/Mac clock skew).
        run.at = secs(20);
        let active_fx = run.handle(Input::Action(Action::SendText {
            text: "skewed active send".to_owned(),
        }));
        let active_view = conversation(&active_fx).expect("conversation while active Sending");
        assert!(active_view.messages.iter().all(|m| m.delivery.is_none()));
        let sent_no_id_fx = run.answer(Tag::Send { local: 3 }, json!({"ok": true}));
        let sent_view = conversation(&sent_no_id_fx).expect("conversation while active Sent");
        assert!(sent_view.messages.iter().all(|m| m.delivery.is_none()));
    }

    fn start_direct(to: &str) -> Input {
        Input::Action(Action::StartDirect { to: to.to_owned() })
    }

    fn direct_conversation(effects: &[Effect]) -> Option<DirectConversationView> {
        events(effects)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                Event::DirectConversation(view) => view.clone(),
                _ => None,
            })
    }

    fn direct_closed(effects: &[Effect]) -> bool {
        events(effects)
            .into_iter()
            .any(|event| matches!(event, Event::DirectConversation(None)))
    }

    #[test]
    fn start_direct_opens_existing_one_on_one_chat_on_normalized_phone_or_email() {
        let mut run = ready_run();

        // Formatted US 10-digit phone number matches existing 1:1 chat 1 (+15555550101).
        let effects = run.handle(start_direct("(555) 555-0101"));
        assert!(direct_conversation(&effects).is_none());
        let conv = conversation(&effects).expect("should open existing chat 1");
        assert_eq!(conv.chat_id, 1);

        // Dash-formatted 10-digit phone number also matches chat 1.
        let effects = run.handle(start_direct("555-555-0101"));
        assert!(direct_conversation(&effects).is_none());
        let conv = conversation(&effects).expect("should keep chat 1 open");
        assert_eq!(conv.chat_id, 1);

        // Trimmed, case-insensitive email matches existing 1:1 chat 4 (sam@example.com).
        let effects = run.handle(start_direct("  Sam@Example.COM "));
        assert!(direct_conversation(&effects).is_none());
        let conv = conversation(&effects).expect("should open existing chat 4");
        assert_eq!(conv.chat_id, 4);

        // A handle that appears only inside group chats (chats 2 & 3) is NOT matched as a 1:1 chat.
        let effects = run.handle(start_direct("+15555550102"));
        assert!(events(&effects).contains(&&Event::Conversation(None)));
        assert_eq!(
            direct_conversation(&effects),
            Some(DirectConversationView {
                to: "+15555550102".to_owned(),
                messages: Vec::new(),
                can_send: true,
            })
        );
    }

    #[test]
    fn start_direct_opens_virtual_conversation_for_new_handle_and_closes_on_open_chat() {
        let mut run = ready_run();
        opened(&mut run, 1, fixture("history-direct.json"));

        // Blank or control-character/newline handles are ignored.
        assert_eq!(run.handle(start_direct("   ")), []);
        assert_eq!(run.handle(start_direct("+15555550199\n")), []);
        assert_eq!(run.handle(start_direct("alex\x00@example.com")), []);

        // Unknown handle closes any open real chat and enters direct mode.
        let effects = run.handle(start_direct("  +15555550199 "));
        assert!(events(&effects).contains(&&Event::Conversation(None)));
        assert_eq!(
            direct_conversation(&effects),
            Some(DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: Vec::new(),
                can_send: true,
            })
        );

        // Opening a real chat exits direct mode and emits DirectConversation(None).
        let effects = run.handle(open(1));
        assert!(direct_closed(&effects));
        assert_eq!(conversation(&effects).map(|c| c.chat_id), Some(1));

        // CloseDirect exits direct mode.
        let effects = run.handle(start_direct("new@example.com"));
        assert_eq!(
            direct_conversation(&effects),
            Some(DirectConversationView {
                to: "new@example.com".to_owned(),
                messages: Vec::new(),
                can_send: true,
            })
        );
        let effects = run.handle(Input::Action(Action::CloseDirect));
        assert!(direct_closed(&effects));
        // Closing again when already closed emits nothing.
        assert_eq!(run.handle(Input::Action(Action::CloseDirect)), []);

        // CloseChat also exits direct mode.
        let _ = run.handle(start_direct("another@example.com"));
        let effects = run.handle(Input::Action(Action::CloseChat));
        assert!(direct_closed(&effects));
    }

    fn send_action(text: &str) -> Input {
        Input::Action(Action::SendText {
            text: text.to_owned(),
        })
    }

    fn watch_msg(row: &Value) -> Input {
        Input::Link(LinkEvent::Notification(parse_notification(
            "message",
            &json!({"message": row}),
        )))
    }

    #[test]
    fn direct_send_uses_to_key_only_and_shows_sending_state() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));

        let effects = run.handle(send_action("Hello"));
        assert_eq!(
            requests(&effects),
            [("send", Some(json!({"to": "+15555550199", "text": "Hello"})))]
        );
        let view = direct_conversation(&effects).expect("expected updated direct conversation");
        assert_eq!(view.to, "+15555550199");
        assert!(view.can_send);
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].body, Body::Text("Hello".to_owned()));
        assert_eq!(view.messages[0].send_state, Some(SendState::Sending));
    }

    #[test]
    fn direct_send_transitions_to_real_chat_when_watch_echo_arrives_first() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));

        let effects = run.handle(send_action("Hello"));
        let [Tag::Send { local }] = tags(&effects)[..] else {
            panic!("expected send tag: {effects:?}");
        };

        // `send` succeeds and triggers an immediate `chats.list` refresh.
        let effects = run.answer(
            Tag::Send { local },
            json!({
                "ok": true,
                "id": 500,
                "guid": "M-500",
                "chat_guid": "iMessage;-;+15555550199"
            }),
        );
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
        let direct = direct_conversation(&effects)
            .expect("still in direct mode while waiting for real chat");
        assert_eq!(direct.messages[0].send_state, Some(SendState::Sent));

        // Watch echo arrives before `chats.list` finishes.
        let effects = run.handle(watch_msg(&json!({
            "id": 500,
            "chat_id": 99,
            "guid": "M-500",
            "is_from_me": true,
            "text": "Hello",
            "created_at": "2026-12-12T10:00:00.000Z"
        })));
        assert!(direct_closed(&effects));
        assert!(
            requests(&effects).contains(&("chats.get", Some(json!({"chat_id": 99})))),
            "expected chats.get for new chat 99: {effects:?}"
        );

        // Answering `chats.get` adds the chat and opens it.
        let effects = run.answer(
            run.get_tag(99),
            json!({
                "id": 99,
                "guid": "iMessage;-;+15555550199",
                "identifier": "+15555550199",
                "is_group": false,
                "participants": ["+15555550199"]
            }),
        );
        let conv = conversation(&effects).expect("should open real chat 99");
        assert_eq!(conv.chat_id, 99);
        assert!(
            requests(&effects)
                .iter()
                .any(|(m, p)| *m == "messages.history" && p.as_ref().unwrap()["chat_id"] == 99)
        );
    }

    #[test]
    fn direct_send_transitions_to_real_chat_when_chats_list_arrives_first() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));

        let effects = run.handle(send_action("Hello"));
        let [Tag::Send { local }] = tags(&effects)[..] else {
            panic!("expected send tag: {effects:?}");
        };

        let effects = run.answer(
            Tag::Send { local },
            json!({
                "ok": true,
                "id": 500,
                "guid": "M-500",
                "chat_guid": "iMessage;-;+15555550199"
            }),
        );
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);

        // `chats.list` answers with the newly created chat 99 before the watch echo arrives.
        let mut list = chats();
        list["chats"].as_array_mut().unwrap().insert(
            0,
            json!({
                "id": 99,
                "guid": "iMessage;-;+15555550199",
                "identifier": "+15555550199",
                "last_message_at": "2026-12-12T10:00:00.000Z",
                "is_group": false,
                "participants": ["+15555550199"],
                "unread_count": 0
            }),
        );
        let effects = run.answer(run.list_tag(), list);
        assert!(direct_closed(&effects));
        let conv = conversation(&effects).expect("should transition to chat 99");
        assert_eq!(conv.chat_id, 99);
        // The promoted outgoing row stays visible until history/echo settles it.
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].send_state, Some(SendState::Sent));

        // History answers with row 500; local send settles without duplication.
        let effects = run.answer(
            run.tag(99, false),
            json!({
                "messages": [{
                    "id": 500,
                    "chat_id": 99,
                    "guid": "M-500",
                    "is_from_me": true,
                    "text": "Hello",
                    "created_at": "2026-12-12T10:00:00.000Z"
                }]
            }),
        );
        let conv = conversation(&effects).expect("updated chat 99");
        assert_eq!(ids(&conv), [500]);
    }

    #[test]
    fn direct_send_failure_and_link_drop_stay_in_direct_mode() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));

        // 1. retry_safe: true error -> NotSent, stays in direct mode.
        let effects = run.handle(send_action("First"));
        let [Tag::Send { local: first }] = tags(&effects)[..] else {
            panic!("expected send tag");
        };
        let effects = run.answer_error(
            Tag::Send { local: first },
            RpcError {
                code: -32000,
                message: "failed".to_owned(),
                data: Some(json!({"retry_safe": true})),
            },
        );
        let view = direct_conversation(&effects).expect("stays in direct mode");
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].send_state, Some(SendState::NotSent));

        // 2. -32001 error -> MaybeSent, stays in direct mode.
        let effects = run.handle(send_action("Second"));
        let [Tag::Send { local: second }] = tags(&effects)[..] else {
            panic!("expected send tag");
        };
        let effects = run.answer_error(
            Tag::Send { local: second },
            serde_json::from_value(fixture("error-maybe-sent.json")).unwrap(),
        );
        let view = direct_conversation(&effects).expect("stays in direct mode");
        assert_eq!(view.messages.len(), 2);
        assert_eq!(view.messages[1].send_state, Some(SendState::MaybeSent));

        // 3. Link drop while Sending -> MaybeSent, can_send becomes false, never auto-retried on reconnect.
        let effects = run.handle(send_action("Third"));
        assert_eq!(requests(&effects).len(), 1);
        let effects = run.handle(ended());
        let view = direct_conversation(&effects).expect("stays in direct mode on link drop");
        assert!(!view.can_send);
        assert_eq!(view.messages.len(), 3);
        assert_eq!(view.messages[2].send_state, Some(SendState::MaybeSent));

        // Reconnect: can_send returns to true and no send is re-issued.
        run.handle(reconnect());
        let effects = link_up(&mut run);
        assert!(requests(&effects).iter().all(|(m, _)| *m != "send"));
        let view = direct_conversation(&effects).expect("can_send restored on reconnect");
        assert!(view.can_send);
        assert_eq!(view.messages[2].send_state, Some(SendState::MaybeSent));

        // 4. -32004 (LANE_BLOCKED) -> NotSent, emits Notice::SendBlocked, restarts link once idle.
        let effects = run.handle(send_action("Fourth"));
        let [Tag::Send { local: fourth }] = tags(&effects)[..] else {
            panic!("expected send tag");
        };
        let effects = run.answer_error(Tag::Send { local: fourth }, rpc_error(LANE_BLOCKED));
        assert!(events(&effects).contains(&&Event::Notice(Notice::SendBlocked)));
        assert!(effects.contains(&Effect::StopLink));
        assert!(effects.contains(&Effect::StartLink));
        let view = direct_conversation(&effects).expect("stays in direct mode after LANE_BLOCKED");
        assert_eq!(view.messages.len(), 4);
        assert_eq!(view.messages[3].send_state, Some(SendState::NotSent));

        // 5. read_only: true -> can_send is false and SendText is dropped.
        let mut ro = Run {
            state: State::new(StateConfig {
                timing: Timing::default(),
                read_only: true,
                remote: false,
                cache_dir: PathBuf::from("/synthetic/cache"),
                seen: SeenMap::default(),
                previews: None,
            }),
            t0: Instant::now(),
            at: Duration::ZERO,
            wall_base: Timestamp::UNIX_EPOCH,
        };
        ro.connect(ready());
        ro.answer(ro.list_tag(), chats());
        let effects = ro.handle(start_direct("+15555550199"));
        let view = direct_conversation(&effects).expect("direct view in read-only");
        assert!(!view.can_send);
        let effects = ro.handle(send_action("Blocked by read-only"));
        assert_eq!(effects, []);
    }

    #[test]
    fn direct_send_without_id_or_chats_get_transitions_via_echo_and_chats_list() {
        // 1. Disconnected direct send immediately shows NotSent and sends nothing.
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));
        run.handle(ended());
        let effects = run.handle(send_action("Offline"));
        assert_eq!(requests(&effects), []);
        let view = direct_conversation(&effects).unwrap();
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].send_state, Some(SendState::NotSent));

        // 2. Older imsg without `chats.get`, and `send` returns `ok: true` without `id` or `chat_guid`.
        let mut status = ready();
        status["methods"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m != "chats.get");
        let mut run = Run::new();
        run.connect(status);
        run.answer(run.list_tag(), chats());
        run.handle(start_direct("+15555550199"));

        let effects = run.handle(send_action("No id hello"));
        let [Tag::Send { local }] = tags(&effects)[..] else {
            panic!("expected send tag");
        };
        // Watch echo arrives BEFORE `send` answers.
        let _ = run.handle(watch_msg(&json!({
            "id": 601,
            "chat_id": 88,
            "guid": "M-601",
            "is_from_me": true,
            "text": "No id hello",
            "created_at": "2026-12-12T10:05:00.000Z"
        })));
        // `send` answers `ok: true` with no `id`: echo settles it and transitions to pending_open(88).
        let effects = run.answer(Tag::Send { local }, json!({"ok": true}));
        assert!(direct_closed(&effects));

        // `chats.list` delivers chat 88, fulfilling `pending_open`.
        let mut list = chats();
        list["chats"].as_array_mut().unwrap().insert(
            0,
            json!({
                "id": 88,
                "guid": "iMessage;-;+15555550199",
                "identifier": "+15555550199",
                "last_message_at": "2026-12-12T10:05:00.000Z",
                "is_group": false,
                "participants": ["+15555550199"],
                "unread_count": 0
            }),
        );
        let effects = run.answer(run.list_tag(), list);
        let conv = conversation(&effects).expect("chats.list should fulfill pending_open(88)");
        assert_eq!(conv.chat_id, 88);
    }

    #[test]
    fn handles_match_rejects_non_phone_letters_and_international_plus_ten_digits() {
        assert!(handles_match("+15555550101", "(555) 555-0101"));
        assert!(handles_match("+15555550101", "555-555-0101"));
        assert!(handles_match("Sam@Example.com", " sam@example.com "));
        assert!(!handles_match("Unit 404", "404"));
        assert!(!handles_match("abc5555550101", "+15555550101"));
        assert!(!handles_match("+5555550101", "+15555550101"));
        assert!(!handles_match("+15555550101", "+5555550101"));
    }

    #[test]
    fn direct_send_echo_settled_on_link_drop_transitions_on_reconnect() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));

        let effects = run.handle(send_action("Hello before drop"));
        assert_eq!(requests(&effects).len(), 1);

        // Watch echo arrives while `send` is still in flight.
        let _ = run.handle(watch_msg(&json!({
            "id": 700,
            "chat_id": 77,
            "guid": "M-700",
            "is_from_me": true,
            "text": "Hello before drop",
            "created_at": "2026-12-12T10:10:00.000Z"
        })));

        // Link drops before `send` answers: echo settles the send during link_gone.
        let _ = run.handle(ended());

        // Reconnect: session must transition out of direct mode into real chat 77 instead of
        // stranding the user in an empty direct pane.
        run.handle(reconnect());
        let effects = link_up(&mut run);
        assert!(
            direct_closed(&effects),
            "reconnect should exit direct mode for settled echo chat 77: {effects:?}"
        );
        assert!(
            requests(&effects).contains(&("chats.get", Some(json!({"chat_id": 77})))),
            "reconnect should fetch chat 77: {effects:?}"
        );

        let effects = run.answer(
            run.get_tag(77),
            json!({
                "id": 77,
                "guid": "iMessage;-;+15555550199",
                "identifier": "+15555550199",
                "is_group": false,
                "participants": ["+15555550199"]
            }),
        );
        let conv = conversation(&effects).expect("should open real chat 77 after reconnect");
        assert_eq!(conv.chat_id, 77);
    }

    #[test]
    fn direct_send_refreshes_chats_list_even_while_older_list_is_in_flight() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));

        // Trigger a periodic chats.list refresh before sending so lists_waiting > 0.
        let pre_effects = run.tick_at(Timing::default().chats_refresh);
        assert_eq!(
            requests(&pre_effects),
            [("chats.list", Some(list_params()))]
        );
        let stale_list_tag = run.list_tag();

        let effects = run.handle(send_action("Hello"));
        let [Tag::Send { local }] = tags(&effects)[..] else {
            panic!("expected send tag");
        };

        // Direct send succeeds while the pre-send chats.list is still unanswered: must still
        // issue a fresh chats.list so the newly created chat is discovered immediately.
        let effects = run.answer(
            Tag::Send { local },
            json!({
                "ok": true,
                "id": 500,
                "guid": "M-500",
                "chat_guid": "iMessage;-;+15555550199"
            }),
        );
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
        let fresh_list_tag = run.list_tag();
        assert_ne!(stale_list_tag, fresh_list_tag);

        // Stale pre-send list answers without chat 99; fresh list answers with chat 99 and transitions.
        let _ = run.answer(stale_list_tag, chats());
        let mut list = chats();
        list["chats"].as_array_mut().unwrap().insert(
            0,
            json!({
                "id": 99,
                "guid": "iMessage;-;+15555550199",
                "identifier": "+15555550199",
                "last_message_at": "2026-12-12T10:00:00.000Z",
                "is_group": false,
                "participants": ["+15555550199"],
                "unread_count": 0
            }),
        );
        let effects = run.answer(fresh_list_tag, list);
        assert!(direct_closed(&effects));
        assert_eq!(conversation(&effects).map(|c| c.chat_id), Some(99));
    }

    #[test]
    fn send_attachment_stages_uploads_dispatches_send_and_cleans_up() {
        let mut run = chat_open();
        let file = PathBuf::from("/synthetic/local/screenshot.png");

        // Attachment-only send.
        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: file.clone(),
            text: None,
        }));
        assert!(
            effects.contains(&Effect::StageUpload(StageJob {
                local: 1,
                path: file.clone(),
            })),
            "{effects:?}"
        );
        assert_eq!(requests(&effects), []);
        let view = conversation(&effects).expect("uploading view");
        assert_eq!(local_rows(&view), [(1, SendState::Uploading)]);
        let row = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Local(1))
            .unwrap();
        assert_eq!(row.body, Body::Text(String::new()));
        assert_eq!(row.attachments.len(), 1);
        assert_eq!(row.attachments[0].kind, AttachmentKind::Photo);
        assert_eq!(row.attachments[0].name, "screenshot.png");

        let staged1 = StagedFile {
            remote_path: "/tmp/tapback-send.aaa111/screenshot.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.aaa111".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 1,
            result: Ok(staged1.clone()),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "chat_guid": "iMessage;-;+15555550101",
                    "file": "/tmp/tapback-send.aaa111/screenshot.png",
                }))
            )]
        );
        let view = conversation(&effects).expect("sending view");
        assert_eq!(local_rows(&view), [(1, SendState::Sending)]);

        let effects = run.answer(send_tag(1), json!({"ok": true, "id": 500}));
        assert!(
            effects.contains(&Effect::CleanupStaged(staged1)),
            "{effects:?}"
        );
        let view = conversation(&effects).expect("sent view");
        assert_eq!(local_rows(&view), [(1, SendState::Sent)]);

        // Attachment + caption send.
        let doc = PathBuf::from("/synthetic/local/report.pdf");
        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: doc.clone(),
            text: Some("See attached".to_owned()),
        }));
        assert!(effects.contains(&Effect::StageUpload(StageJob {
            local: 2,
            path: doc,
        })));
        let view = conversation(&effects).expect("doc uploading view");
        let row2 = view
            .messages
            .iter()
            .find(|m| m.key == MessageKey::Local(2))
            .unwrap();
        assert_eq!(row2.attachments[0].kind, AttachmentKind::File);
        assert_eq!(row2.attachments[0].name, "report.pdf");
        assert_eq!(row2.body, Body::Text("See attached".to_owned()));

        let staged2 = StagedFile {
            remote_path: "/tmp/tapback-send.bbb222/report.pdf".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.bbb222".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(staged2.clone()),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "chat_guid": "iMessage;-;+15555550101",
                    "file": "/tmp/tapback-send.bbb222/report.pdf",
                    "text": "See attached",
                }))
            )]
        );
        let effects = run.answer(send_tag(2), json!({"ok": true, "id": 501}));
        assert!(effects.contains(&Effect::CleanupStaged(staged2)));
    }

    #[test]
    fn send_attachment_stage_failure_or_disconnect_during_upload_marks_not_sent() {
        let mut run = chat_open();

        // Stage failure marks NotSent without dispatching `send`.
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/a.png"),
            text: None,
        }));
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 1,
            result: Err("file is empty".to_owned()),
        }));
        assert_eq!(requests(&effects), []);
        assert!(
            effects.contains(&Effect::Emit(Event::Notice(Notice::UploadFailed))),
            "{effects:?}"
        );
        let view = conversation(&effects).expect("not sent view");
        assert_eq!(local_rows(&view), [(1, SendState::NotSent)]);

        // Link drop mid-upload marks NotSent; late Staged(Ok) queues cleanup for reconnect and
        // never dispatches `send`.
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/b.png"),
            text: None,
        }));
        let effects = run.handle(ended());
        let view = conversation(&effects).expect("upload not sent on disconnect");
        assert_eq!(
            local_rows(&view),
            [(1, SendState::NotSent), (2, SendState::NotSent)]
        );

        let late_staged = StagedFile {
            remote_path: "/tmp/tapback-send.late1/b.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.late1".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(late_staged.clone()),
        }));
        assert_eq!(requests(&effects), [], "never dispatch after disconnect");
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::CleanupStaged(_))),
            "defer remote cleanup while link is down: {effects:?}"
        );

        // Once link reconnects, deferred cleanup runs.
        run.ticks_until(secs(1));
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        let effects = run.answer(Tag::Subscribe, json!({"subscription": 2}));
        assert!(
            effects.contains(&Effect::CleanupStaged(late_staged)),
            "deferred cleanup runs on reconnect: {effects:?}"
        );
    }

    #[test]
    fn send_attachment_link_gone_during_rpc_marks_maybe_sent_and_defers_cleanup_until_reconnect() {
        let mut run = chat_open();
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/photo.jpg"),
            text: Some("hi".to_owned()),
        }));
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.rpc1/photo.jpg".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.rpc1".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 1,
            result: Ok(staged.clone()),
        }));
        assert_eq!(requests(&effects).len(), 1);

        // Drop the link while `send` RPC is in flight.
        let effects = run.handle(ended());
        let view = conversation(&effects).expect("maybe sent view");
        assert_eq!(local_rows(&view), [(1, SendState::MaybeSent)]);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::CleanupStaged(_))),
            "do not run ssh cleanup against downed link: {effects:?}"
        );

        // Reconnect flushes the deferred cleanup.
        run.ticks_until(secs(1));
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        let effects = run.answer(Tag::Subscribe, json!({"subscription": 2}));
        assert!(
            effects.contains(&Effect::CleanupStaged(staged)),
            "deferred cleanup must run on reconnect: {effects:?}"
        );
    }

    #[test]
    fn send_attachment_echo_settlement_handles_two_row_applescript_and_attachment_only() {
        let echo = |id: i64, text: &str, name: Option<&str>| {
            let attachments = name.map_or_else(Vec::new, |n| {
                vec![json!({
                    "transfer_name": n,
                    "mime_type": "image/png",
                    "total_bytes": 123,
                    "missing": false
                })]
            });
            let params = json!({
                "message": {
                    "id": id,
                    "chat_id": 1,
                    "guid": format!("MSG-{id:04}"),
                    "sender": "+15555550101",
                    "is_from_me": true,
                    "text": text,
                    "created_at": "2026-12-09T13:01:00.000Z",
                    "attachments": attachments,
                    "reactions": []
                }
            });
            Input::Link(LinkEvent::Notification(parse_notification(
                "message", &params,
            )))
        };
        let stage_ok = |run: &mut Run, local: u64, name: &str, text: Option<&str>| {
            run.handle(Input::Action(Action::SendAttachment {
                path: PathBuf::from(format!("/synthetic/local/{name}")),
                text: text.map(str::to_owned),
            }));
            run.handle(Input::Staged(StageOutcome {
                local,
                result: Ok(StagedFile {
                    remote_path: format!("/tmp/tapback-send.e{local}/{name}"),
                    cleanup_dir: None,
                }),
            }));
            let effects = run.answer(send_tag(local), json!({"ok": true}));
            assert_eq!(
                local_rows(&conversation(&effects).unwrap()),
                [(local, SendState::Sent)]
            );
        };

        let mut run = chat_open();

        // 1. Attachment + caption without SendResult.id: settles on separate text-only echo.
        stage_ok(&mut run, 1, "one.png", Some("caption one"));
        let effects = run.handle(echo(200, "caption one", None));
        assert_eq!(local_rows(&conversation(&effects).unwrap()), []);

        // 2. Attachment + caption without SendResult.id: settles on combined row with `\u{FFFC}`.
        stage_ok(&mut run, 2, "two.png", Some("caption two"));
        let effects = run.handle(echo(201, "\u{FFFC}caption two", Some("two.png")));
        assert_eq!(local_rows(&conversation(&effects).unwrap()), []);

        // 3. Attachment-only without SendResult.id: settles on fresh row with attachments.
        stage_ok(&mut run, 3, "three.png", None);
        let effects = run.handle(echo(202, "\u{FFFC}", Some("three.png")));
        assert_eq!(local_rows(&conversation(&effects).unwrap()), []);
    }

    #[test]
    fn send_attachment_read_only_and_disconnected_guards() {
        let mut ro = ready_run();
        ro.state.read_only = true;
        opened(&mut ro, 1, page(100..103));
        let effects = ro.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/pic.png"),
            text: None,
        }));
        assert!(effects.is_empty(), "read-only drops silently: {effects:?}");

        let mut run = chat_open();
        run.handle(ended());
        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/pic.png"),
            text: Some("offline".to_owned()),
        }));
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::StageUpload(_))),
            "must not stage while disconnected: {effects:?}"
        );
        let view = conversation(&effects).expect("not sent row");
        assert_eq!(local_rows(&view), [(1, SendState::NotSent)]);
    }

    #[test]
    fn direct_send_attachment_stages_dispatches_to_and_transitions() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));
        let photo = PathBuf::from("/synthetic/local/screenshot.png");

        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: photo.clone(),
            text: None,
        }));
        assert!(effects.contains(&Effect::StageUpload(StageJob {
            local: 1,
            path: photo,
        })));
        assert_eq!(requests(&effects), []);
        let view = direct_conversation(&effects).expect("direct uploading view");
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].key, MessageKey::Local(1));
        assert_eq!(view.messages[0].send_state, Some(SendState::Uploading));
        assert_eq!(view.messages[0].body, Body::Text(String::new()));
        assert_eq!(view.messages[0].attachments[0].kind, AttachmentKind::Photo);
        assert_eq!(view.messages[0].attachments[0].name, "screenshot.png");

        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.dir1/screenshot.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.dir1".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 1,
            result: Ok(staged.clone()),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "to": "+15555550199",
                    "file": "/tmp/tapback-send.dir1/screenshot.png",
                }))
            )]
        );
        let view = direct_conversation(&effects).expect("direct sending view");
        assert_eq!(view.messages[0].send_state, Some(SendState::Sending));

        let effects = run.answer(
            send_tag(1),
            json!({"ok": true, "chat_guid": "iMessage;-;+15555550199"}),
        );
        assert!(effects.contains(&Effect::CleanupStaged(staged)));
        assert!(requests(&effects).contains(&("chats.list", Some(list_params()))));

        let effects = run.handle(watch_msg(&json!({
            "id": 501,
            "chat_id": 99,
            "guid": "M-501",
            "is_from_me": true,
            "text": "\u{FFFC}",
            "created_at": "2026-12-12T10:00:00.000Z",
            "attachments": [{
                "transfer_name": "screenshot.png",
                "mime_type": "image/png",
                "total_bytes": 123,
                "missing": false
            }]
        })));
        assert!(direct_closed(&effects));
        assert!(requests(&effects).contains(&("chats.get", Some(json!({"chat_id": 99})))));
    }

    #[test]
    fn direct_send_attachment_with_caption_includes_text_and_cleans_up() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));
        let doc = PathBuf::from("/synthetic/local/notes.pdf");

        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: doc.clone(),
            text: Some("See attached".to_owned()),
        }));
        assert!(effects.contains(&Effect::StageUpload(StageJob {
            local: 1,
            path: doc,
        })));
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.dir2/notes.pdf".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.dir2".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 1,
            result: Ok(staged.clone()),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "to": "+15555550199",
                    "file": "/tmp/tapback-send.dir2/notes.pdf",
                    "text": "See attached",
                }))
            )]
        );

        let effects = run.answer(
            send_tag(1),
            json!({"ok": true, "id": 502, "chat_guid": "iMessage;-;+15555550199"}),
        );
        assert!(effects.contains(&Effect::CleanupStaged(staged)));
    }

    #[test]
    fn direct_send_attachment_failure_and_disconnect_during_upload_mark_not_sent() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));

        // Upload failure marks NotSent and emits UploadFailed without dispatching `send`.
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/a.png"),
            text: None,
        }));
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 1,
            result: Err("upload failed".to_owned()),
        }));
        assert_eq!(requests(&effects), []);
        assert!(effects.contains(&Effect::Emit(Event::Notice(Notice::UploadFailed))));
        let view = direct_conversation(&effects).expect("direct not sent view");
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].send_state, Some(SendState::NotSent));

        // Link drop mid-upload marks NotSent; late Staged(Ok) defers cleanup and never sends.
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/b.png"),
            text: Some("caption".to_owned()),
        }));
        let effects = run.handle(ended());
        let view = direct_conversation(&effects).expect("direct disconnect view");
        assert_eq!(view.messages.len(), 2);
        assert_eq!(view.messages[1].send_state, Some(SendState::NotSent));

        let late_staged = StagedFile {
            remote_path: "/tmp/tapback-send.dlate/b.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.dlate".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(late_staged.clone()),
        }));
        assert_eq!(requests(&effects), []);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::CleanupStaged(_))),
            "defer cleanup while link is down: {effects:?}"
        );

        // Sending while disconnected marks NotSent without staging.
        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/c.png"),
            text: None,
        }));
        assert!(!effects.iter().any(|e| matches!(e, Effect::StageUpload(_))));
        let view = direct_conversation(&effects).expect("offline not sent row");
        assert_eq!(view.messages.len(), 3);
        assert_eq!(view.messages[2].send_state, Some(SendState::NotSent));

        // Reconnect flushes deferred cleanup.
        run.ticks_until(secs(1));
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        let effects = run.answer(Tag::Subscribe, json!({"subscription": 2}));
        assert!(
            effects.contains(&Effect::CleanupStaged(late_staged)),
            "deferred cleanup runs on reconnect: {effects:?}"
        );
    }

    #[test]
    fn direct_send_attachment_link_drop_in_flight_marks_maybe_sent_and_defers_cleanup() {
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/photo.jpg"),
            text: Some("hi".to_owned()),
        }));
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.drpc/photo.jpg".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.drpc".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 1,
            result: Ok(staged.clone()),
        }));
        assert_eq!(requests(&effects).len(), 1);

        let effects = run.handle(ended());
        let view = direct_conversation(&effects).expect("direct maybe sent view");
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].send_state, Some(SendState::MaybeSent));
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::CleanupStaged(_))),
            "do not run cleanup against downed link: {effects:?}"
        );

        run.ticks_until(secs(1));
        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        let effects = run.answer(Tag::Subscribe, json!({"subscription": 2}));
        assert!(
            effects.contains(&Effect::CleanupStaged(staged)),
            "deferred cleanup must run on reconnect: {effects:?}"
        );
    }

    #[test]
    fn direct_attachment_uploading_across_transition_uses_chat_guid_when_known() {
        // 1. Transition via watch echo with `created_guid` from `send` response.
        let mut run = ready_run();
        run.handle(start_direct("+15555550199"));
        run.handle(send_action("First"));
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/second.png"),
            text: Some("Second".to_owned()),
        }));
        run.answer(
            send_tag(1),
            json!({"ok": true, "id": 500, "chat_guid": "iMessage;-;+15555550199"}),
        );
        let effects = run.handle(watch_msg(&json!({
            "id": 500,
            "chat_id": 99,
            "guid": "M-500",
            "is_from_me": true,
            "text": "First",
            "created_at": "2026-12-12T10:00:00.000Z"
        })));
        assert!(direct_closed(&effects));
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.tr1/second.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.tr1".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(staged),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "chat_guid": "iMessage;-;+15555550199",
                    "file": "/tmp/tapback-send.tr1/second.png",
                    "text": "Second",
                }))
            )]
        );

        // 2. Transition via `chats.list` (`try_transition_direct_from_chats`).
        let mut run = ready_run();
        run.handle(start_direct("+15555550197"));
        run.handle(send_action("First"));
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/third.png"),
            text: None,
        }));
        let effects = run.answer(send_tag(1), json!({"ok": true, "id": 700}));
        let Some(Tag::ChatsList { seq }) = tags(&effects)
            .into_iter()
            .find(|tag| matches!(tag, Tag::ChatsList { .. }))
        else {
            panic!("expected chats.list tag: {effects:?}");
        };
        let effects = run.answer(
            Tag::ChatsList { seq },
            json!({
                "chats": [{
                    "id": 101,
                    "guid": "iMessage;-;+15555550197",
                    "name": "",
                    "identifier": "+15555550197",
                    "service": "iMessage",
                    "participants": ["+15555550197"],
                    "last_message_at": "2026-12-12T10:02:00.000Z"
                }]
            }),
        );
        assert!(direct_closed(&effects));
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.tr3/third.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.tr3".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(staged),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "chat_guid": "iMessage;-;+15555550197",
                    "file": "/tmp/tapback-send.tr3/third.png",
                }))
            )]
        );
    }

    #[test]
    fn direct_attachment_uploading_across_transition_handles_missing_guid_and_chats_get() {
        // 1. Watch echo transitions before `chats.get` returns and `send` omitted `chat_guid` ->
        // falls back to `to` instead of ever sending `"chat_guid": ""`.
        let mut run = ready_run();
        run.handle(start_direct("+15555550198"));
        run.handle(send_action("First"));
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/follow.png"),
            text: None,
        }));
        run.answer(send_tag(1), json!({"ok": true, "id": 600}));
        let effects = run.handle(watch_msg(&json!({
            "id": 600,
            "chat_id": 100,
            "guid": "M-600",
            "is_from_me": true,
            "text": "First",
            "created_at": "2026-12-12T10:01:00.000Z"
        })));
        assert!(direct_closed(&effects));
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.tr2/follow.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.tr2".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(staged),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "to": "+15555550198",
                    "file": "/tmp/tapback-send.tr2/follow.png",
                }))
            )]
        );

        // 2. When `chats.get` arrives before `staged()`, `staged()` resolves `chat_guid` from open.
        let mut run = ready_run();
        run.handle(start_direct("+15555550196"));
        run.handle(send_action("First"));
        run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/fourth.png"),
            text: None,
        }));
        run.answer(send_tag(1), json!({"ok": true, "id": 800}));
        let effects = run.handle(watch_msg(&json!({
            "id": 800,
            "chat_id": 102,
            "guid": "M-800",
            "is_from_me": true,
            "text": "First",
            "created_at": "2026-12-12T10:03:00.000Z"
        })));
        assert!(direct_closed(&effects));
        let Some(Tag::ChatsGet { chat_id: 102, seq }) = tags(&effects)
            .into_iter()
            .find(|tag| matches!(tag, Tag::ChatsGet { chat_id: 102, .. }))
        else {
            panic!("expected chats.get tag: {effects:?}");
        };
        let _ = run.answer(
            Tag::ChatsGet { chat_id: 102, seq },
            json!({
                "id": 102,
                "guid": "iMessage;-;+15555550196",
                "name": "",
                "identifier": "+15555550196",
                "service": "iMessage",
                "participants": ["+15555550196"],
                "last_message_at": "2026-12-12T10:03:00.000Z"
            }),
        );
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.tr4/fourth.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.tr4".to_owned()),
        };
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(staged),
        }));
        assert_eq!(
            requests(&effects),
            [(
                "send",
                Some(json!({
                    "chat_guid": "iMessage;-;+15555550196",
                    "file": "/tmp/tapback-send.tr4/fourth.png",
                }))
            )]
        );
    }

    #[test]
    fn format_chat_preview_rules() {
        let names = HashMap::from([("+15555550102".to_owned(), "Sam".to_owned())]);
        let loaded_from = |value: Value| Loaded::new(serde_json::from_value(value).unwrap());

        let incoming_control = loaded_from(json!({
            "id": 1, "chat_id": 1, "guid": "P1", "sender": "+15555550101",
            "is_from_me": false, "text": "Hello\n\tworld", "created_at": at(1),
        }));
        assert_eq!(
            format_chat_preview(&incoming_control, false, &names),
            "Hello world"
        );

        let outgoing = loaded_from(json!({
            "id": 2, "chat_id": 1, "guid": "P2", "sender": "+15555550100",
            "is_from_me": true, "text": "On my way", "created_at": at(2),
        }));
        assert_eq!(
            format_chat_preview(&outgoing, false, &names),
            "You: On my way"
        );

        let group_sam = loaded_from(json!({
            "id": 3, "chat_id": 2, "guid": "P3", "sender": "+15555550102",
            "is_from_me": false, "text": "Coffee?", "created_at": at(3),
        }));
        assert_eq!(
            format_chat_preview(&group_sam, true, &names),
            "Sam: Coffee?"
        );

        let single_photo = loaded_from(json!({
            "id": 4, "chat_id": 1, "guid": "P4", "sender": "+15555550101",
            "is_from_me": false, "text": "", "created_at": at(4),
            "attachments": [{"mime_type": "image/jpeg", "transfer_name": "pic.jpg"}],
        }));
        assert_eq!(format_chat_preview(&single_photo, false, &names), "Photo");

        let two_outgoing_photos = loaded_from(json!({
            "id": 5, "chat_id": 1, "guid": "P5", "sender": "+15555550100",
            "is_from_me": true, "text": "", "created_at": at(5),
            "attachments": [
                {"mime_type": "image/jpeg", "transfer_name": "a.jpg"},
                {"mime_type": "image/png", "transfer_name": "b.png"},
            ],
        }));
        assert_eq!(
            format_chat_preview(&two_outgoing_photos, false, &names),
            "You: 2 Photos"
        );

        let single_file = loaded_from(json!({
            "id": 6, "chat_id": 1, "guid": "P6", "sender": "+15555550101",
            "is_from_me": false, "text": "", "created_at": at(6),
            "attachments": [{"mime_type": "application/pdf", "transfer_name": "report.pdf"}],
        }));
        assert_eq!(
            format_chat_preview(&single_file, false, &names),
            "report.pdf"
        );

        let two_mixed = loaded_from(json!({
            "id": 7, "chat_id": 1, "guid": "P7", "sender": "+15555550101",
            "is_from_me": false, "text": "", "created_at": at(7),
            "attachments": [
                {"mime_type": "image/jpeg", "transfer_name": "a.jpg"},
                {"mime_type": "application/pdf", "transfer_name": "report.pdf"},
            ],
        }));
        assert_eq!(
            format_chat_preview(&two_mixed, false, &names),
            "2 Attachments"
        );

        let unsent = loaded_from(json!({
            "id": 8, "chat_id": 1, "guid": "P8", "sender": "+15555550101",
            "is_from_me": false, "text": "withdrawn", "unsent_at": at(8),
            "created_at": at(8),
        }));
        assert_eq!(
            format_chat_preview(&unsent, false, &names),
            "Message unsent"
        );

        let unsupported = loaded_from(json!({
            "id": 9, "chat_id": 1, "guid": "P9", "sender": "+15555550101",
            "is_from_me": false, "text": "", "created_at": at(9),
        }));
        assert_eq!(
            format_chat_preview(&unsupported, false, &names),
            "Unsupported message"
        );

        let long_emoji = "\u{1F389}".repeat(130);
        let emoji_msg = loaded_from(json!({
            "id": 10, "chat_id": 1, "guid": "P10", "sender": "+15555550101",
            "is_from_me": false, "text": long_emoji, "created_at": at(10),
        }));
        let truncated = format_chat_preview(&emoji_msg, false, &names);
        assert_eq!(truncated.chars().count(), 120);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated, format!("{}…", "\u{1F389}".repeat(119)));
    }

    #[test]
    fn watch_arrival_updates_preview_and_older_mutation_does_not_clobber() {
        let mut run = ready_run();

        // Reaction rows do not populate message preview.
        run.handle(notify(&fixture("notify-reaction.json")));
        assert!(run.state.chat_previews.is_empty());

        // Live non-reaction arrival for uncached chat 1 populates preview and emits Event::Chats.
        let effects = run.handle(notify(&fixture("notify-new.json")));
        let list = chat_list(&effects).expect("live arrival must emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 1)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("Running late")
        );

        // Live edit and unsend for an older message_id (200) must leave tracked 301 unchanged.
        let mut older_edit = fixture("notify-edited.json");
        older_edit["params"]["message"]["id"] = json!(200);
        older_edit["params"]["message"]["guid"] = json!("MSG-0200");
        older_edit["params"]["message"]["text"] = json!("Older message edit");
        let effects = run.handle(notify(&older_edit));
        assert!(chat_list(&effects).is_none());
        assert_eq!(
            run.state.chat_previews.get(&1).map(|p| p.text.as_str()),
            Some("Running late")
        );

        let mut older_unsend = fixture("notify-unsent.json");
        older_unsend["params"]["message"]["id"] = json!(200);
        older_unsend["params"]["message"]["guid"] = json!("MSG-0200");
        let effects = run.handle(notify(&older_unsend));
        assert!(chat_list(&effects).is_none());
        assert_eq!(
            run.state.chat_previews.get(&1).map(|p| p.text.as_str()),
            Some("Running late")
        );

        // Live edit matching tracked message_id 301 updates preview and emits Event::Chats.
        let effects = run.handle(notify(&fixture("notify-edited.json")));
        let list = chat_list(&effects).expect("latest edit must emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 1)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("Running a bit late")
        );

        // Live unsend matching tracked message_id 301 updates preview and emits Event::Chats.
        let effects = run.handle(notify(&fixture("notify-unsent.json")));
        let list = chat_list(&effects).expect("latest unsend must emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 1)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("Message unsent")
        );
    }

    #[test]
    fn active_send_updates_preview_and_failed_send_reverts() {
        // 1. Chat with stored rows reverts back to newest stored message on NotSent / MaybeSent.
        let mut run = chat_open();
        let effects = run.handle(say("On my way"));
        let list = chat_list(&effects).expect("sending text must emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 1)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("You: On my way")
        );

        let effects = run.answer_error(send_tag(1), delivery_error(-32603, true, "not_started"));
        let list = chat_list(&effects).expect("NotSent must revert preview and emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 1)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("hello")
        );

        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/pic.png"),
            text: None,
        }));
        let list = chat_list(&effects).expect("Uploading attachment must emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 1)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("You: Photo")
        );
        let staged = StagedFile {
            remote_path: "/tmp/tapback-send.rev1/pic.png".to_owned(),
            cleanup_dir: Some("/tmp/tapback-send.rev1".to_owned()),
        };
        run.handle(Input::Staged(StageOutcome {
            local: 2,
            result: Ok(staged),
        }));
        let effects = run.answer_error(send_tag(2), maybe_sent());
        let list =
            chat_list(&effects).expect("MaybeSent must revert preview and emit Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 1)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("hello")
        );

        // 2. Chat with no stored rows reverts to None when send fails.
        run.handle(open(4));
        run.answer(run.tag(4, false), json!({ "messages": [] }));
        let effects = run.handle(say("First message"));
        let list = chat_list(&effects).expect("active send on empty chat emits Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 4)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("You: First message")
        );

        let effects = run.answer_error(send_tag(3), maybe_sent());
        let list = chat_list(&effects).expect("MaybeSent on empty chat emits Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 4)
                .and_then(|c| c.last_message_preview.as_deref()),
            None
        );

        // Uploading failure on empty chat also reverts to None.
        let effects = run.handle(Input::Action(Action::SendAttachment {
            path: PathBuf::from("/synthetic/local/report.pdf"),
            text: None,
        }));
        let list = chat_list(&effects).expect("Uploading file on empty chat emits Event::Chats");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 4)
                .and_then(|c| c.last_message_preview.as_deref()),
            Some("You: report.pdf")
        );
        let effects = run.handle(Input::Staged(StageOutcome {
            local: 4,
            result: Err("upload failed".to_owned()),
        }));
        let list = chat_list(&effects).expect("Failed upload on empty chat reverts to None");
        assert_eq!(
            list.iter()
                .find(|c| c.id == 4)
                .and_then(|c| c.last_message_preview.as_deref()),
            None
        );
    }

    fn chat_preview_of(list: &[ChatView], chat_id: i64) -> Option<&str> {
        list.iter()
            .find(|c| c.id == chat_id)
            .and_then(|c| c.last_message_preview.as_deref())
    }

    fn group_batch(
        id: i64,
        chat_id: i64,
        sender: &str,
        sender_name: Option<&str>,
        text: &str,
    ) -> Value {
        json!({
            "messages": [{
                "id": id,
                "chat_id": chat_id,
                "guid": format!("G{id}"),
                "sender": sender,
                "sender_name": sender_name,
                "is_from_me": false,
                "text": text,
                "created_at": "2026-12-09T11:00:00.000Z"
            }]
        })
    }

    #[test]
    fn contacts_ready_refreshes_group_preview_sender_and_chats_list_prunes() {
        let mut run = Run::new();
        run.connect(pending());
        let initial_chats = json!({
            "chats": [
                {
                    "id": 1, "guid": "iMessage;-;+15555550102", "name": "+15555550102",
                    "contact_name": "", "identifier": "+15555550102",
                    "last_message_at": "2026-12-09T12:30:00.000Z", "is_group": false,
                    "participants": ["+15555550102"]
                },
                {
                    "id": 2, "guid": "iMessage;+;chat000000000000001", "name": "Weekend plans",
                    "display_name": "Weekend plans", "identifier": "chat000000000000001",
                    "last_message_at": "2026-12-09T11:00:00.000Z", "is_group": true,
                    "participants": ["+15555550101", "+15555550102"]
                },
                {
                    "id": 3, "guid": "iMessage;+;chat000000000000002", "name": "Hike crew",
                    "display_name": "Hike crew", "identifier": "chat000000000000002",
                    "last_message_at": "2026-12-09T10:00:00.000Z", "is_group": true,
                    "participants": ["+15555550103", "+15555550104"]
                }
            ]
        });
        run.answer(run.list_tag(), initial_chats.clone());

        // Open group chat 3 then switch to group chat 2 so chat 3 is cached and chat 2 is open,
        // both with unresolved handle senders before Contacts::Ready.
        opened(
            &mut run,
            3,
            group_batch(302, 3, "+15555550103", None, "Trailhead?"),
        );
        opened(
            &mut run,
            2,
            group_batch(202, 2, "+15555550102", None, "Coffee?"),
        );
        run.handle(prefetch_chats(vec![3]));
        assert_eq!(
            run.state.chat_previews.get(&2).map(|p| p.text.as_str()),
            Some("+15555550102: Coffee?")
        );
        assert_eq!(
            run.state.chat_previews.get(&3).map(|p| p.text.as_str()),
            Some("+15555550103: Trailhead?")
        );

        run.tick_at(Timing::default().contacts_poll);
        run.answer(CONTACTS, ready());
        let list_tag = run.list_tag();
        let reload_tag = run.tag(2, false);

        // chats.list resolves +15555550102 -> "Sam", refreshing open group chat 2's preview prefix.
        let mut resolved_chats = initial_chats;
        resolved_chats["chats"][0]["name"] = json!("Sam");
        resolved_chats["chats"][0]["contact_name"] = json!("Sam");
        let list = chat_list(&run.answer(list_tag, resolved_chats.clone()))
            .expect("resolved contacts chats.list emits Event::Chats");
        assert_eq!(chat_preview_of(&list, 2), Some("Sam: Coffee?"));

        // Reload open chat 2 completes and re-arms prefetch for chat 3 with resolved sender_name.
        let effects = run.answer(
            reload_tag,
            group_batch(202, 2, "+15555550102", Some("Sam"), "Coffee?"),
        );
        let [Tag::Prefetch { chat_id: 3, epoch }] = tags(&effects)[..] else {
            panic!("expected re-triggered prefetch for chat 3: {effects:?}");
        };
        let effects = run.answer(
            Tag::Prefetch { chat_id: 3, epoch },
            group_batch(302, 3, "+15555550103", Some("Jordan"), "Trailhead?"),
        );
        let list = chat_list(&effects).expect("refreshed prefetch for chat 3 emits Event::Chats");
        assert_eq!(chat_preview_of(&list, 3), Some("Jordan: Trailhead?"));

        // Removing chat 3 from chats.list prunes its entry from chat_previews.
        let refresh_at = run.at + Timing::default().chats_refresh;
        run.tick_at(refresh_at);
        resolved_chats["chats"].as_array_mut().unwrap().pop();
        run.answer(run.list_tag(), resolved_chats);
        assert!(run.state.chat_previews.contains_key(&2));
        assert!(!run.state.chat_previews.contains_key(&3));
    }
}
