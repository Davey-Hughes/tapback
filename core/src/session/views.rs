//! View-ready data the session hands a window, and the attachment copies its runner makes.

use std::path::PathBuf;

use jiff::Timestamp;

use crate::attach::AttachError;
use crate::stage::StagedFile;

/// One row of the chat list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatView {
    /// imsg's id for the chat, which `Action::OpenChat` takes.
    pub id: i64,
    /// The chat's GUID, which stays valid when the Mac's database is replaced, unlike `id`.
    pub guid: String,
    pub title: String,
    pub last_message_at: Option<Timestamp>,
    /// Single-line preview of the chat's newest non-reaction message, when loaded or observed.
    pub last_message_preview: Option<String>,
    /// The Mac counts unread messages in the chat and one is newer than the last time tapback saw
    /// the chat.
    pub unread: bool,
    pub is_group: bool,
    /// True when a 1:1 chat resolves to a contact name or a group has a display name or at least
    /// one known participant.
    pub known_contact: bool,
    /// Additional searchable metadata (handles, participant addresses, and resolved names) so
    /// front ends can match handles even when `title` shows a contact or group name.
    pub search_terms: String,
}

/// One message returned by `messages.search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHitView {
    pub chat_id: i64,
    pub chat_title: String,
    pub message_id: i64,
    /// Who sent it; `None` for messages from the user.
    pub sender: Option<String>,
    pub from_me: bool,
    pub text: String,
    pub at: Timestamp,
}

/// The open chat, ready to draw.
// The flags are independent facts a window draws separately; an enum would only rename them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationView {
    pub chat_id: i64,
    pub title: String,
    pub is_group: bool,
    /// Oldest first.
    pub messages: Vec<MessageView>,
    /// An older page may exist: the last page loaded was full and had something new in it.
    pub has_older: bool,
    pub loading_older: bool,
    /// A newer page may exist: the conversation was opened at a historical anchor and has not
    /// reached the live tail.
    pub has_newer: bool,
    pub loading_newer: bool,
    /// The link is connected, imsg has not said its send lane is blocked, and the session is not
    /// read-only.
    pub can_send: bool,
}

/// A virtual 1:1 conversation for a handle that does not have a real chat yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectConversationView {
    pub to: String,
    /// Local outgoing sends in this virtual chat, oldest first.
    pub messages: Vec<MessageView>,
    /// The link is connected, imsg has not said its send lane is blocked, and the session is not
    /// read-only.
    pub can_send: bool,
}

/// What a message row is told apart by: a row imsg stored, or a send that has no row yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageKey {
    Row(i64),
    Local(u64),
}

/// One message, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageView {
    pub key: MessageKey,
    pub from_me: bool,
    /// Who sent it; `None` for messages from the user.
    pub sender: Option<String>,
    pub body: Body,
    pub at: Timestamp,
    pub edited: bool,
    pub reply: Option<ReplyView>,
    pub reactions: Vec<ReactionCount>,
    pub attachments: Vec<AttachmentView>,
    /// How a send is going; `None` for a row imsg stored.
    pub send_state: Option<SendState>,
    /// Delivery or read receipt for the latest outgoing stored row in the open live-tail chat.
    pub delivery: Option<DeliveryStatus>,
    /// Root message GUID for messages belonging to a thread; `None` for standalone messages.
    pub thread_id: Option<String>,
    /// Number of non-unsent replies in the thread (`0` when `thread_id` is `None`).
    pub thread_reply_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// Empty when the message is only attachments.
    Text(String),
    Unsent,
    /// Nothing imsg gave us can be drawn: no text, no attachment, not unsent.
    Unsupported,
}

/// What a reply answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyView {
    /// The start of the answered message, which is loaded.
    Quote(String),
    /// The answered message is not loaded.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionCount {
    /// `love`, `like`, `dislike`, `laugh`, `emphasis`, `question`, or the emoji of a custom
    /// reaction.
    pub kind: String,
    pub count: usize,
    /// The user is one of the reactors.
    pub mine: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentView {
    pub kind: AttachmentKind,
    pub name: String,
    pub bytes: Option<u64>,
    pub preview: PreviewState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Photo,
    File,
    /// The file is gone from the Mac.
    Missing,
}

/// How generating an inline preview for a photo attachment is going.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PreviewState {
    #[default]
    None,
    Loading,
    Ready(PathBuf),
    Failed(String),
}

/// How sending a message is going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendState {
    Uploading,
    Sending,
    Sent,
    NotSent,
    /// imsg could not say whether the message went out, or the link dropped before it answered.
    /// Never sent again on its own: sending again could deliver it twice.
    MaybeSent,
}

/// Delivery or read receipt reported by `message.send_status` for an outgoing stored row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    Delivered { at: Option<Timestamp> },
    Read { at: Option<Timestamp> },
    SentAsSms,
    Failed,
}

/// How opening an attachment is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentState {
    /// Being copied from the Mac: `done` bytes so far of `total`, when imsg gave the size.
    Fetching {
        done: u64,
        total: Option<u64>,
    },
    /// The viewer has started.
    Opened,
    Failed(AttachError),
}

/// An attachment for the runner to copy from the Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchJob {
    pub message_id: i64,
    pub index: usize,
    /// The file's path on the Mac.
    pub remote: String,
    /// Where the copy goes in the cache.
    pub dest: PathBuf,
}

/// How copying an attachment ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchOutcome {
    pub message_id: i64,
    pub index: usize,
    /// The copy's path in the cache.
    pub result: Result<PathBuf, AttachError>,
}

/// A photo preview for the runner to convert into a cached JPEG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreviewJob {
    pub message_id: i64,
    pub index: usize,
    /// The original photo's path on the Mac.
    pub remote: String,
    /// Where the JPEG preview goes in the cache.
    pub dest: PathBuf,
}

/// How converting a photo preview ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreviewOutcome {
    pub message_id: i64,
    pub index: usize,
    /// The cached preview's path, or why conversion failed.
    pub result: Result<PathBuf, String>,
}

/// A local file for the runner to validate and stage on the Mac before `send` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StageJob {
    pub local: u64,
    pub path: PathBuf,
}

/// How staging a local file for `send` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StageOutcome {
    pub local: u64,
    pub result: Result<StagedFile, String>,
}
