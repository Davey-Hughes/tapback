//! The session: what a window asks for (actions), what it is told (events), and the state machine
//! between them and imsg.
//!
//! The state machine is pure: inputs in, effects out, with the time passed in. Every rule is
//! tested without threads, a clock or a child process; the runner that owns the link carries out
//! the effects.

mod runner;
mod seen;
mod state;
mod views;

use std::path::PathBuf;
use std::time::Duration;

use jiff::Timestamp;

pub use runner::{PreviewOptions, Session, SessionOptions};
pub use seen::SeenMap;
pub use state::handles_match;
pub use views::{
    AttachmentKind, AttachmentState, AttachmentView, Body, ChatView, ConversationView,
    DeliveryStatus, DirectConversationView, MessageKey, MessageView, PreviewState, ReactionCount,
    ReplyView, SearchHitView, SendState,
};

/// What a window asks the session to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Show this chat's messages.
    OpenChat {
        chat_id: i64,
    },
    /// Show this chat's messages around a historical message instead of the live tail.
    OpenChatAt {
        chat_id: i64,
        message_id: i64,
        at: Timestamp,
    },
    CloseChat,
    /// Start a 1:1 conversation with `to`: opens an existing 1:1 chat when one matches, else
    /// enters virtual direct-compose mode until the first message creates a real chat.
    StartDirect {
        to: String,
    },
    /// Leave virtual direct-compose mode without opening another chat.
    CloseDirect,
    /// Load the page of history before the oldest message shown.
    LoadOlder,
    /// Load the page of history after the newest message shown.
    LoadNewer,
    /// Return a detached historical conversation to the live tail.
    JumpToLatest,
    /// The chat's newest message is on screen.
    Seen {
        chat_id: i64,
    },
    /// Send to the open chat. When the session cannot send now (the link is not connected, or imsg
    /// said its send lane is blocked), the message shows in the chat as not sent and is never sent
    /// later; in read-only mode it is dropped.
    SendText {
        text: String,
    },
    /// Send a local file (and optional caption text) to the open chat. When the session cannot
    /// send now, the message shows in the chat as not sent and is never sent later; in read-only
    /// mode it is dropped.
    SendAttachment {
        path: PathBuf,
        text: Option<String>,
    },
    /// Open the attachment at `index` on a message.
    OpenAttachment {
        message_id: i64,
        index: usize,
    },
    /// Load an inline preview for the photo attachment at `index` on a message.
    LoadPreview {
        message_id: i64,
        index: usize,
    },
    /// Start the link now: instead of waiting out the backoff, or again after it failed.
    Reconnect,
    /// Search full message history through imsg's `messages.search` RPC.
    SearchMessages {
        query: String,
        chat_id: Option<i64>,
    },
    /// Cancel any in-flight search so a late response is ignored.
    ClearSearch,
    /// Hints which closed chats the session may warm in `ChatCache` when idle, in priority order.
    PrefetchChats {
        chat_ids: Vec<i64>,
    },
}

/// Settings governing automatic inline photo preview prefetching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewSettings {
    /// Largest original photo size, in bytes, that auto-prefetches without a click.
    pub prefetch_max_bytes: u64,
}

/// What the session tells a window: view-ready data, never terminal types, so any front end can
/// draw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Link(LinkState),
    /// The whole chat list, newest first. Sent only when it differs from the last one sent.
    Chats(Vec<ChatView>),
    /// The open chat, or `None` once no chat is open.
    Conversation(Option<ConversationView>),
    /// The virtual new-chat conversation, or `None` once direct mode ends.
    DirectConversation(Option<DirectConversationView>),
    /// How an `Action::OpenAttachment` is going: `Fetching` while it is copied from the Mac, in ssh
    /// mode only, then `Opened` or `Failed`.
    Attachment {
        message_id: i64,
        index: usize,
        state: AttachmentState,
    },
    Notice(Notice),
    /// Whether imsg is still loading contact names.
    ContactsLoading(bool),
    /// Outcome of `Action::SearchMessages`.
    SearchResults {
        query: String,
        results: Vec<SearchHitView>,
        unsupported: bool,
        error: Option<String>,
    },
    /// `Action::OpenChat` could not open `chat_id` (not in the list and `chats.get` is
    /// unavailable or failed).
    OpenChatFailed {
        chat_id: i64,
    },
    /// The last event. `fatal` says why when the session ended without being closed.
    Ended {
        fatal: Option<String>,
    },
}

/// The link to imsg, as the status bar shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkState {
    /// The first start: imsg has not answered yet.
    Connecting,
    /// imsg passed the startup checks and the watch feed is live.
    Connected,
    /// The link dropped and starts again in `retry_in`; `attempt` counts the tries since a link
    /// last stayed connected for `Timing::backoff_reset_after`.
    Reconnecting { attempt: u32, retry_in: Duration },
    /// The link stopped for a reason that retrying cannot fix, so it waits for
    /// `Action::Reconnect`.
    Failed { reason: FailReason },
}

/// Why the link stopped for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailReason {
    /// imsg lacks a method tapback needs: `status` does not list it, or imsg does not know a
    /// method tapback asks for at startup.
    MissingMethod(String),
    /// imsg refused the params of `method`, which tapback asks for at startup: this imsg speaks a
    /// version of the protocol tapback was not written for.
    Incompatible { method: String },
    /// Nothing runs at the configured imsg path.
    ImsgNotFound,
    /// ssh is not installed on this machine.
    SshNotFound,
    /// ssh could not reach or log in to the Mac; `detail` is its stderr tail.
    SshRefused { detail: Vec<String> },
}

/// Something a window should tell the user that is not an error of the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// The Mac's message database cannot be read, which usually means imsg lacks Full Disk
    /// Access. Sent once per streak of refusals, which ends when a request gets through, the link
    /// connects or the link goes; meanwhile the session keeps asking.
    DatabaseUnavailable,
    /// imsg's send lane was blocked; the link restarts to clear it.
    SendBlocked,
    /// Contact names did not load, so chats show handles.
    ContactsUnavailable,
    /// Staging or uploading an attachment failed before `send` ran.
    UploadFailed,
}

/// The session's clocks. Tests shrink them to milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How often the runner sends a tick. No deadline below resolves finer than this.
    pub tick: Duration,
    /// How often `status` is asked again while contact names load.
    pub contacts_poll: Duration,
    /// How long contact names may take to load before the session stops asking.
    pub contacts_give_up: Duration,
    /// How often the chat list is fetched again: read state and renames do not arrive on the
    /// watch feed.
    pub chats_refresh: Duration,
    /// The first wait before the link starts again, or before a request that found the database
    /// unreadable is asked again. Each try after it waits twice as long as the one before.
    pub backoff_start: Duration,
    /// The longest of those waits.
    pub backoff_max: Duration,
    /// How long a link must stay connected before the wait goes back to `backoff_start`.
    pub backoff_reset_after: Duration,
    /// How often cached attachments and previews are pruned in the background.
    pub prune_interval: Duration,
    /// How often `message.send_status` is polled while the latest outgoing message is recent
    /// (under 2 minutes old).
    pub send_status_fast: Duration,
    /// How often `message.send_status` is polled while the latest outgoing message is between
    /// 2 minutes and 24 hours old.
    pub send_status_slow: Duration,
}

impl Default for Timing {
    /// imsg reports contacts unavailable for a few seconds after it starts, so a poll every 2 s
    /// fills names in soon after, and a minute without them means they are not coming.
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            contacts_poll: Duration::from_secs(2),
            contacts_give_up: Duration::from_secs(60),
            chats_refresh: Duration::from_secs(60),
            backoff_start: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            backoff_reset_after: Duration::from_secs(60),
            prune_interval: Duration::from_hours(24),
            send_status_fast: Duration::from_secs(5),
            send_status_slow: Duration::from_secs(30),
        }
    }
}
