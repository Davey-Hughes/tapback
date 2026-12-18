//! The window's state: what the session last said, and where the user is in it.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use ratatui::layout::Rect;
use tapback_core::config::MessageStyle;
use tapback_core::session::{
    Action, AttachmentKind, AttachmentState, AttachmentView, Body, ChatView, ConversationView,
    DirectConversationView, Event, LinkState, MessageKey, MessageView, Notice, PreviewState,
    ReplyView, SearchHitView, handles_match,
};

use crate::attach_prompt::StagedAttachment;
use crate::clipboard::ClipboardError;
use crate::compose::Draft;
use crate::images::{DecodeJob, DecodeOutcome, DecodeResult, ImageStore};
use crate::state::UiState;
use crate::wrap::find_matches;

/// The pane that keys go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    List,
    Messages,
    Compose,
}

/// Modal editing mode for the compose pane when `[ui].vim` is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VimMode {
    #[default]
    Insert,
    Normal,
}

/// First key of a two-key Vim command waiting for its second key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingKey {
    G,
    D,
    C,
    R,
}

impl PendingKey {
    #[must_use]
    pub const fn as_char(self) -> char {
        match self {
            Self::G => 'g',
            Self::D => 'd',
            Self::C => 'c',
            Self::R => 'r',
        }
    }
}

/// How long typing pauses before unified search dispatches a full-history RPC search.
pub(crate) const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

/// Maximum number of visible non-open chats sent to the session's idle prefetch scheduler.
pub(crate) const PREFETCH_CHAT_LIMIT: usize = 8;

/// Maximum number of local sent attachment paths remembered for `e` retry after failure.
const MAX_SENT_ATTACHMENT_HISTORY: usize = 64;

/// Which conversation the compose box currently targets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ComposeTarget {
    Chat(i64),
    Direct(String),
}

/// What selecting a row in the unified Search overlay opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchTarget {
    /// Open the chat with this id.
    Chat(i64),
    /// Open the message hit at this index in `SearchState::results`.
    Message(usize),
}

/// What selecting a row in the New Chat overlay opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewChatTarget {
    /// Jump to an existing 1:1 chat.
    Existing(i64),
    /// Start a virtual direct conversation with this phone number or email.
    Direct(String),
}

/// Where the last frame put what the mouse can hit, and how much of the conversation it showed.
/// The input side reads it; each frame builds it afresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Areas {
    /// The chat list's pane, border included.
    pub list: Rect,
    /// The conversation's pane, border included.
    pub messages: Rect,
    /// The compose box, border included.
    pub compose: Rect,
    /// Each chat row on screen, with its chat's id.
    pub chat_rows: Vec<(Rect, i64)>,
    /// Each attachment placeholder on screen, with its message's id and its index on the message.
    pub placeholders: Vec<(Rect, i64, usize)>,
    /// Each visible inline photo slot on screen (including reserved pre-decode slots), with its
    /// message's id and its index on the message.
    pub photos: Vec<(Rect, i64, usize)>,
    /// The rows of each message on screen, as much of it as shows, with its index in the
    /// conversation.
    pub message_rows: Vec<(Rect, usize)>,
    /// Clickable thread quote headers and `↳ N replies` footers on screen, with
    /// `(thread_id, message_index)`.
    pub thread_triggers: Vec<(Rect, String, usize)>,
    /// The newest message's last row is on screen.
    pub newest_on_screen: bool,
    /// The oldest loaded message's first row is on screen.
    pub oldest_on_screen: bool,
    /// Bounds of the unified Search overlay while open, for click-outside dismissal.
    pub search_overlay: Option<Rect>,
    /// Each selectable row rendered inside the unified Search overlay, with its target.
    pub search_rows: Vec<(Rect, SearchTarget)>,
    /// Bounds of the New Chat overlay while open, for click-outside dismissal.
    pub new_chat_overlay: Option<Rect>,
    /// Each selectable row rendered inside the New Chat overlay, with its target.
    pub new_chat_rows: Vec<(Rect, NewChatTarget)>,
    /// Bounds of the Attach file modal while open, for click-outside dismissal.
    pub attach_overlay: Option<Rect>,
    /// Bounds of the read-only Thread overlay while open, for click-outside dismissal and wheel.
    pub thread_overlay: Rect,
    /// Inner content rect of the read-only Thread overlay while open.
    pub thread_inner: Rect,
    /// Rendered rows of each projected thread message (`[parent?, reply_0, ...]`).
    pub thread_rows: Vec<(Rect, usize)>,
    /// Each attachment placeholder on screen inside the Thread overlay.
    pub thread_placeholders: Vec<(Rect, i64, usize)>,
    /// Each visible inline photo slot on screen inside the Thread overlay.
    pub thread_photos: Vec<(Rect, i64, usize)>,
}

/// Read-only Thread modal overlay state (`t` on a thread message or clicking a thread trigger).
#[derive(Debug, Default)]
pub(crate) struct ThreadState {
    pub(crate) open_thread_id: Option<String>,
    /// Index into the projected thread messages: `[parent?, reply_0, reply_1, ...]`.
    pub(crate) cursor: usize,
    pub(crate) scroll_from_bottom: usize,
    pub(crate) scroll_anchor: Option<(MessageKey, isize)>,
    /// The next frame reveals `cursor` inside the thread viewport, then clears this.
    pub(crate) reveal_cursor: bool,
}

/// New Chat modal overlay state (`Ctrl-T` anywhere, `c` outside compose).
#[derive(Debug, Default)]
pub(crate) struct NewChatState {
    pub open: bool,
    pub input: Draft,
    /// Selected index across `App::new_chat_items()`.
    pub cursor: usize,
    /// First display row shown inside the overlay's scrollable list viewport.
    pub offset: usize,
    /// Inline validation message shown when the user confirms an invalid handle.
    pub error: Option<String>,
}

/// Attach file modal state (`Ctrl-A` anywhere or `A` outside compose when `can_send`).
#[derive(Debug, Default)]
pub(crate) struct AttachPromptState {
    pub open: bool,
    pub input: Draft,
    pub candidates: Vec<String>,
    pub error: Option<String>,
}

/// Unified Search modal overlay state (`/` outside compose, `Ctrl-F`, `Ctrl-K`).
#[derive(Debug, Default)]
pub(crate) struct SearchState {
    pub open: bool,
    pub query: Draft,
    /// Monotonic deadline after which `on_tick` dispatches `Action::SearchMessages`.
    pub debounce_deadline: Option<Instant>,
    /// True while waiting for `Event::SearchResults` for `submitted_query`.
    pub searching: bool,
    /// Trimmed query last submitted over RPC.
    pub submitted_query: Option<String>,
    /// Full-history message hits, or open-chat fallback hits when `local_fallback` is true.
    pub results: Vec<SearchHitView>,
    /// True when `imsg` does not support `messages.search` and results came from the open chat.
    pub local_fallback: bool,
    pub error: Option<String>,
    /// Selected index across selectable items (matching chats followed by message hits).
    pub cursor: usize,
    /// First display row shown inside the overlay's scrollable list viewport.
    pub offset: usize,
}

/// Status-line activity for opening an attachment, a failed inline preview, or a chat that could
/// not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityState {
    Attachment(AttachmentState),
    PreviewFailed(String),
    ChatUnavailable,
    Notice(String),
}

/// How opening one attachment or loading a preview is going, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub message_id: i64,
    pub index: usize,
    /// The attachment's name, kept from its first event: the chat can close before it opens.
    pub name: String,
    pub state: ActivityState,
}

/// The window's state.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags, each read on its own"
)]
#[derive(Debug)]
pub struct App {
    pub focus: Focus,
    /// The selected row of the chat list.
    pub chat_cursor: usize,
    /// The selected message of the open chat: an index into its messages.
    pub message_cursor: Option<usize>,
    /// How far the conversation is scrolled up, in rows from its newest row.
    pub scroll_from_bottom: u16,
    /// Top visible message and offset `(top as isize - span.start as isize)` when scrolled up,
    /// keeping on-screen text stationary as messages or inline photos load above or below.
    pub(crate) scroll_anchor: Option<(MessageKey, isize)>,
    /// Each chat's unsent text, by chat id.
    pub drafts: HashMap<i64, Draft>,
    /// Each virtual direct chat's unsent text, by recipient handle.
    pub direct_drafts: HashMap<String, Draft>,
    pub areas: Areas,
    /// The next frame scrolls the selected message fully on screen, then clears this.
    pub(crate) reveal_cursor: bool,
    /// The next frame centers the selected message vertically, then clears this.
    pub(crate) center_cursor: bool,
    /// The next frame reveals the `loading older messages…` banner at row 0, then clears this.
    pub(crate) reveal_loading_older: bool,
    /// The next frame reveals the `loading newer messages…` banner at the bottom, then clears this.
    pub(crate) reveal_loading_newer: bool,
    /// The next loop iteration clears and redraws the full terminal (set by Ctrl-L).
    pub(crate) clear_screen: bool,
    /// The first chat on screen.
    pub(crate) list_offset: usize,
    /// Newest first.
    pub(crate) chats: Vec<ChatView>,
    pub(crate) conversation: Option<ConversationView>,
    /// Virtual new-chat conversation when composing to a handle with no real chat yet.
    pub(crate) direct: Option<DirectConversationView>,
    /// Recipient handle remembered across `DirectConversation(None)` -> `Conversation(Some(_))`
    /// transitions so focus, `opened`, `chat_cursor`, and follow-up drafts carry over.
    pub(crate) pending_direct_to: Option<String>,
    pub(crate) link: LinkState,
    /// The notices in force, one per kind, each with when it last came.
    pub(crate) notices: Vec<(Notice, Timestamp)>,
    /// When a reconnecting link tries next, read on the clock when the session said so.
    pub(crate) retry_at: Option<Timestamp>,
    /// The attachment opened last, or being opened. Only the newest is kept, so a finished one
    /// gives way to the next instead of holding the status line.
    pub(crate) activity: Option<Activity>,
    pub(crate) read_only: bool,
    /// The mouse is captured, so the hints can mention clicks.
    pub(crate) mouse: bool,
    /// How consecutive-sender message groups are framed in the conversation pane.
    pub(crate) message_style: MessageStyle,
    /// Where imsg was looked for, as "imsg not found" names it: `<path> on <host>` over ssh,
    /// `<path>` locally.
    pub(crate) imsg_location: Option<String>,
    /// The zone that "today", "this week" and the day separators are read in.
    pub(crate) tz: TimeZone,
    pub(crate) clock: fn() -> Timestamp,
    pub(crate) mono_clock: fn() -> Instant,
    /// The chat the window last asked the session to open, which is where the session sends.
    pub(crate) opened: Option<i64>,
    /// True once the window has attempted to auto-open the initially selected chat (or the user
    /// opened a chat directly), preventing retry loops if the initial open fails.
    pub(crate) initial_open_attempted: bool,
    /// The newest message `Seen` was sent for, kept while it stays on screen.
    pub(crate) seen_newest: Option<MessageKey>,
    /// The oldest message `LoadOlder` was sent for, kept while it stays on screen.
    pub(crate) older_asked: Option<MessageKey>,
    /// The newest message `LoadNewer` was sent for, kept while it stays on screen.
    pub(crate) newer_asked: Option<MessageKey>,
    /// Per-conversation decoded image store, `None` when inline photos are disabled or unsupported.
    pub(crate) images: Option<ImageStore>,
    /// Whether opt-in modal Vim motions and compose editing are enabled (`[ui].vim`).
    pub vim: bool,
    /// Current Vim mode in the compose pane when `vim` is enabled.
    pub vim_mode: VimMode,
    /// Pending first key of a two-key Vim sequence (`g`, `d`, `c`, `r`).
    pub(crate) pending_key: Option<PendingKey>,
    /// Preferred character column kept across consecutive `j`/`k` motions in compose Normal mode.
    pub(crate) vim_desired_col: Option<usize>,
    /// Whether an undo snapshot has already been saved for the current Insert session.
    pub(crate) insert_undo_saved: bool,
    /// When true, the chat list hides unknown handles/unnamed groups without known participants.
    pub known_only: bool,
    /// Where persisted UI toggles (`ui.toml`) are loaded from and saved to, when configured.
    pub(crate) ui_state_path: Option<PathBuf>,
    /// True while imsg is still warming up contact names.
    pub(crate) contacts_loading: bool,
    /// Active post-jump highlight query in the open conversation (`n`/`N` step, `Esc` clears).
    pub(crate) active_message_search: Option<String>,
    /// Index into `message_search_matches()` of the currently focused match.
    pub(crate) message_search_match: Option<usize>,
    /// Unified Search modal overlay (`/` outside compose, `Ctrl-F`, `Ctrl-K`).
    pub(crate) search: SearchState,
    /// New Chat modal overlay (`Ctrl-T` anywhere, `c` outside compose).
    pub(crate) new_chat: NewChatState,
    /// Transient status-line hint (for example when a write shortcut is pressed in read-only mode).
    pub(crate) status_hint: Option<String>,
    /// Deferred jump from a search hit `(chat_id, message_id, at, query)` once history loads.
    pub(crate) pending_search_jump: Option<(i64, i64, Timestamp, String)>,
    /// Search hit waiting for initial `loading_newer` completion so the cursor stays on it.
    pub(crate) pending_recenter: Option<(i64, MessageKey)>,
    /// Chat awaiting return to the live tail after `JumpToLatest` or sending from detached history.
    pub(crate) pending_jump_to_latest: Option<i64>,
    /// Last prefetch target list emitted after draw, used to suppress duplicate actions.
    pub(crate) last_prefetch_targets: Vec<i64>,
    /// Attach file path prompt modal.
    pub(crate) attach_prompt: AttachPromptState,
    /// Read-only Thread modal overlay.
    pub(crate) thread: ThreadState,
    /// Per-conversation staged attachment shown as a chip above the compose input.
    pub(crate) staged_attachments: HashMap<ComposeTarget, StagedAttachment>,
    /// Compose target awaiting an off-UI-thread clipboard image read, taken by the main event loop.
    pub(crate) pending_clipboard_target: Option<ComposeTarget>,
    /// Outgoing attachments sent by the window, matched to `MessageKey::Local` ids once the
    /// session echoes the pending row so `e` can re-stage a failed send.
    pub(crate) pending_sent_attachments: VecDeque<(ComposeTarget, String, PathBuf)>,
    /// Local send id -> original local file path for `e` retry after `NotSent`/`MaybeSent`.
    pub(crate) sent_attachment_paths: HashMap<u64, PathBuf>,
    /// Home directory used for `~` expansion in the Attach file modal.
    pub(crate) home_dir: Option<PathBuf>,
    pub(crate) quit: bool,
}

impl App {
    #[cfg(test)]
    #[must_use]
    pub fn new(read_only: bool, mouse: bool) -> App {
        Self::with_images(read_only, mouse, None)
    }

    #[must_use]
    pub fn with_images(read_only: bool, mouse: bool, images: Option<ImageStore>) -> App {
        App {
            focus: Focus::List,
            chat_cursor: 0,
            message_cursor: None,
            scroll_from_bottom: 0,
            scroll_anchor: None,
            drafts: HashMap::new(),
            direct_drafts: HashMap::new(),
            areas: Areas::default(),
            reveal_cursor: false,
            center_cursor: false,
            reveal_loading_older: false,
            reveal_loading_newer: false,
            clear_screen: false,
            list_offset: 0,
            chats: Vec::new(),
            conversation: None,
            direct: None,
            pending_direct_to: None,
            link: LinkState::Connecting,
            notices: Vec::new(),
            retry_at: None,
            activity: None,
            read_only,
            mouse,
            message_style: MessageStyle::default(),
            imsg_location: None,
            tz: TimeZone::system(),
            clock: Timestamp::now,
            mono_clock: Instant::now,
            opened: None,
            initial_open_attempted: false,
            seen_newest: None,
            older_asked: None,
            newer_asked: None,
            images,
            vim: false,
            vim_mode: VimMode::Insert,
            pending_key: None,
            vim_desired_col: None,
            insert_undo_saved: false,
            known_only: false,
            ui_state_path: None,
            contacts_loading: false,
            active_message_search: None,
            message_search_match: None,
            search: SearchState::default(),
            new_chat: NewChatState::default(),
            status_hint: None,
            pending_search_jump: None,
            pending_recenter: None,
            pending_jump_to_latest: None,
            last_prefetch_targets: Vec::new(),
            attach_prompt: AttachPromptState::default(),
            thread: ThreadState::default(),
            staged_attachments: HashMap::new(),
            pending_clipboard_target: None,
            pending_sent_attachments: VecDeque::new(),
            sent_attachment_paths: HashMap::new(),
            home_dir: tapback_core::dirs::home_dir(),
            quit: false,
        }
    }

    /// Takes a pending clipboard read request for the main loop to run off the UI thread.
    pub fn take_clipboard_request(&mut self) -> Option<ComposeTarget> {
        self.pending_clipboard_target.take()
    }

    /// Applies the result of a background clipboard image capture.
    pub fn on_clipboard_read(
        &mut self,
        target: ComposeTarget,
        result: Result<StagedAttachment, ClipboardError>,
    ) {
        match result {
            Ok(staged) => {
                let matches_active = self.compose_target().as_ref() == Some(&target);
                self.staged_attachments.insert(target, staged);
                if matches!(
                    self.activity.as_ref().map(|a| &a.state),
                    Some(ActivityState::Notice(_))
                ) {
                    self.activity = None;
                }
                if matches_active {
                    self.focus = Focus::Compose;
                    self.vim_mode = VimMode::Insert;
                    self.clear_vim_pending();
                    self.insert_undo_saved = false;
                }
            }
            Err(err) => {
                self.set_notice_activity(err.to_string());
            }
        }
    }

    /// Records a transient user-facing status notice in the status bar activity slot.
    pub(crate) fn set_notice_activity(&mut self, message: impl Into<String>) {
        self.activity = Some(Activity {
            message_id: 0,
            index: 0,
            name: String::new(),
            state: ActivityState::Notice(message.into()),
        });
    }

    /// The staged attachment for the open sendable chat or virtual direct conversation, if any.
    #[must_use]
    pub(crate) fn active_staged_attachment(&self) -> Option<&StagedAttachment> {
        if self.read_only {
            return None;
        }
        if let Some(conv) = self.conversation.as_ref().filter(|c| c.can_send) {
            return self
                .staged_attachments
                .get(&ComposeTarget::Chat(conv.chat_id));
        }
        let direct = self.direct.as_ref().filter(|d| d.can_send)?;
        self.staged_attachments
            .get(&ComposeTarget::Direct(direct.to.clone()))
    }

    /// Remembers a newly dispatched attachment send so it can be paired with its `MessageKey::Local`
    /// row when the session echoes it back.
    pub(crate) fn record_pending_sent_attachment(
        &mut self,
        target: ComposeTarget,
        name: String,
        path: PathBuf,
    ) {
        while self.pending_sent_attachments.len() >= MAX_SENT_ATTACHMENT_HISTORY {
            self.pending_sent_attachments.pop_front();
        }
        self.pending_sent_attachments
            .push_back((target, name, path));
    }

    fn match_local_sent_attachments(&mut self) {
        let (target, messages) = if let Some(conv) = &self.conversation {
            (ComposeTarget::Chat(conv.chat_id), conv.messages.as_slice())
        } else if let Some(direct) = &self.direct {
            (
                ComposeTarget::Direct(direct.to.clone()),
                direct.messages.as_slice(),
            )
        } else {
            return;
        };
        for msg in messages {
            let MessageKey::Local(local) = msg.key else {
                continue;
            };
            let Some(first) = msg.attachments.first() else {
                continue;
            };
            if self.sent_attachment_paths.contains_key(&local) {
                continue;
            }
            if let Some(pos) = self
                .pending_sent_attachments
                .iter()
                .position(|(t, name, _)| *t == target && name == &first.name)
                && let Some((_, _, path)) = self.pending_sent_attachments.remove(pos)
            {
                if self.sent_attachment_paths.len() >= MAX_SENT_ATTACHMENT_HISTORY
                    && let Some(&oldest) = self.sent_attachment_paths.keys().min()
                {
                    self.sent_attachment_paths.remove(&oldest);
                }
                self.sent_attachment_paths.insert(local, path);
            }
        }
    }

    /// Loads persisted UI toggles from `path` and remembers it for subsequent toggles.
    pub fn set_ui_state_path(&mut self, path: PathBuf) {
        let state = UiState::load(&path);
        self.known_only = state.known_only;
        self.ui_state_path = Some(path);
    }

    /// Clears any in-flight two-key Vim sequence and vertical-motion preferred column.
    pub(crate) fn clear_vim_pending(&mut self) {
        self.pending_key = None;
        self.vim_desired_col = None;
    }

    /// Chats matching the unified Search query (case-insensitive substring of `title` or
    /// `search_terms`), in `self.chats` order. Returns all chats when the query is empty.
    #[must_use]
    pub(crate) fn search_chat_matches(&self) -> Vec<&ChatView> {
        let needle = self.search.query.text().trim();
        self.chats
            .iter()
            .filter(|chat| {
                needle.is_empty()
                    || !find_matches(&chat.title, needle).is_empty()
                    || !find_matches(&chat.search_terms, needle).is_empty()
            })
            .collect()
    }

    /// Selectable targets in the unified Search overlay: matching chats followed by message hits.
    #[must_use]
    pub(crate) fn search_targets(&self) -> Vec<SearchTarget> {
        let mut targets: Vec<SearchTarget> = self
            .search_chat_matches()
            .into_iter()
            .map(|chat| SearchTarget::Chat(chat.id))
            .collect();
        if !self.search.query.text().trim().is_empty() {
            targets.extend((0..self.search.results.len()).map(SearchTarget::Message));
        }
        targets
    }

    /// Re-clamps the unified Search cursor after chats or message hits change.
    pub(crate) fn clamp_search_cursor(&mut self) {
        let count = self.search_targets().len();
        self.search.cursor = self.search.cursor.min(count.saturating_sub(1));
    }

    /// Selectable targets in the New Chat overlay: matching existing 1:1 chats followed by a
    /// `Direct` action entry when the trimmed input is a valid handle not already matched.
    #[must_use]
    pub(crate) fn new_chat_items(&self) -> Vec<NewChatTarget> {
        let needle = self.new_chat.input.text().trim();
        let mut items: Vec<NewChatTarget> = Vec::new();
        let mut exact_handle_match = false;
        for chat in self.chats.iter().filter(|chat| !chat.is_group) {
            let handle_matched = !needle.is_empty() && chat_matches_handle(chat, needle);
            exact_handle_match |= handle_matched;
            if needle.is_empty()
                || handle_matched
                || !find_matches(&chat.title, needle).is_empty()
                || !find_matches(&chat.search_terms, needle).is_empty()
            {
                items.push(NewChatTarget::Existing(chat.id));
            }
        }
        if !exact_handle_match && is_valid_direct_handle(needle) {
            items.push(NewChatTarget::Direct(needle.to_owned()));
        }
        items
    }

    /// Re-clamps the New Chat modal cursor after the chat list changes.
    pub(crate) fn clamp_new_chat_cursor(&mut self) {
        let count = self.new_chat_items().len();
        self.new_chat.cursor = self.new_chat.cursor.min(count.saturating_sub(1));
    }

    /// Remaining time until the unified Search debounce timer fires, or `None` when idle.
    #[must_use]
    pub fn next_timeout(&self) -> Option<Duration> {
        if !self.search.open {
            return None;
        }
        let deadline = self.search.debounce_deadline?;
        Some(deadline.saturating_duration_since((self.mono_clock)()))
    }

    /// Dispatches the pending unified Search RPC if its debounce deadline has elapsed.
    pub fn on_tick(&mut self) -> Vec<Action> {
        if !self.search.open {
            self.search.debounce_deadline = None;
            return Vec::new();
        }
        let Some(deadline) = self.search.debounce_deadline else {
            return Vec::new();
        };
        if (self.mono_clock)() < deadline {
            return Vec::new();
        }
        self.dispatch_search_now()
    }

    /// Immediately submits the current unified Search query over RPC, clearing any debounce timer.
    pub(crate) fn dispatch_search_now(&mut self) -> Vec<Action> {
        self.search.debounce_deadline = None;
        let query = self.search.query.text().trim().to_owned();
        if query.is_empty() {
            self.search.searching = false;
            self.search.submitted_query = None;
            self.search.results.clear();
            self.search.local_fallback = false;
            self.search.error = None;
            return Vec::new();
        }
        self.search.submitted_query = Some(query.clone());
        self.search.searching = true;
        self.search.results.clear();
        self.search.local_fallback = false;
        self.search.error = None;
        vec![Action::SearchMessages {
            query,
            chat_id: None,
        }]
    }

    #[must_use]
    pub fn images_enabled(&self) -> bool {
        self.images.is_some()
    }

    /// Applies a finished background photo decode and reports whether the visible screen changed.
    pub fn on_image_decoded(&mut self, result: DecodeResult) -> bool {
        let Some(images) = &mut self.images else {
            return false;
        };
        match images.on_decoded(result) {
            DecodeOutcome::Ignored => false,
            DecodeOutcome::Ready { visible } => visible,
            DecodeOutcome::Failed {
                key: (message_id, index),
                reason,
            } => {
                self.set_preview_failed(message_id, index, reason);
                true
            }
        }
    }

    pub fn set_terminal_focused(&mut self, focused: bool) {
        if let Some(images) = &mut self.images {
            images.set_focused(focused);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn terminal_focused(&self) -> bool {
        self.images.as_ref().is_none_or(ImageStore::is_focused)
    }

    pub fn retransmit_images(&mut self) {
        if let Some(images) = &mut self.images {
            images.retransmit();
        }
    }

    #[must_use]
    pub fn visible_decode_jobs(&self) -> Vec<DecodeJob> {
        self.images
            .as_ref()
            .map_or_else(Vec::new, ImageStore::visible_pending_jobs)
    }

    pub fn take_kitty_deletes(&mut self) -> Option<String> {
        self.images
            .as_mut()
            .and_then(ImageStore::take_delete_escape)
    }

    pub fn take_clear_screen(&mut self) -> bool {
        std::mem::take(&mut self.clear_screen)
    }

    fn prefetch_candidates(&self) -> Vec<i64> {
        let visible = self.visible_chats();
        let open_id = self
            .opened
            .or_else(|| self.conversation.as_ref().map(|c| c.chat_id));
        let mut targets = Vec::with_capacity(PREFETCH_CHAT_LIMIT);
        let mut push_unique = |id: i64| {
            if targets.len() < PREFETCH_CHAT_LIMIT && Some(id) != open_id && !targets.contains(&id)
            {
                targets.push(id);
            }
        };

        for chat in &visible {
            if chat.unread {
                push_unique(chat.id);
            }
        }
        for idx in [
            self.chat_cursor.checked_sub(1),
            Some(self.chat_cursor),
            self.chat_cursor.checked_add(1),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(chat) = visible.get(idx) {
                push_unique(chat.id);
            }
        }
        for chat in &visible {
            push_unique(chat.id);
        }

        targets
    }

    /// Returns an updated prefetch target list when the visible candidate set changes.
    pub fn take_prefetch_action(&mut self) -> Option<Action> {
        let targets = self.prefetch_candidates();
        if targets == self.last_prefetch_targets {
            return None;
        }
        self.last_prefetch_targets.clone_from(&targets);
        Some(Action::PrefetchChats { chat_ids: targets })
    }

    pub fn close_images(&mut self) {
        if let Some(images) = &mut self.images {
            images.clear();
        }
    }

    #[must_use]
    pub fn should_quit(&self) -> bool {
        self.quit
    }

    /// Takes in what the session says.
    pub fn on_session(&mut self, event: Event) {
        match event {
            Event::Link(link) => {
                // A link that is back has a new child, whose send lane is clear, and its startup
                // asks the database again.
                if link == LinkState::Connected {
                    self.notices
                        .retain(|(notice, _)| *notice == Notice::ContactsUnavailable);
                    self.newer_asked = None;
                    self.older_asked = None;
                }
                // The time of the next try rather than the wait: the window redraws only on
                // events, so a wait would still read "4 s" long after they had passed.
                self.retry_at = match &link {
                    LinkState::Reconnecting { retry_in, .. } if !retry_in.is_zero() => {
                        (self.clock)().saturating_add(*retry_in).ok()
                    }
                    _ => None,
                };
                self.link = link;
            }
            Event::Chats(chats) => self.set_chats(chats),
            Event::Conversation(conversation) => self.set_conversation(conversation),
            Event::DirectConversation(direct) => self.set_direct(direct),
            Event::Attachment {
                message_id,
                index,
                state,
            } => self.attachment(message_id, index, state),
            Event::Notice(notice) => {
                // Kept by kind, so that a lesser notice never hides one that matters more.
                self.notices.retain(|(kind, _)| *kind != notice);
                self.notices.push((notice, (self.clock)()));
            }
            Event::ContactsLoading(loading) => {
                self.contacts_loading = loading;
            }
            Event::SearchResults {
                query,
                results,
                unsupported,
                error,
            } => self.on_search_results(&query, results, unsupported, error),
            Event::OpenChatFailed { chat_id } => self.on_open_chat_failed(chat_id),
            Event::Ended { .. } => self.quit = true,
        }
    }

    fn on_search_results(
        &mut self,
        query: &str,
        results: Vec<SearchHitView>,
        unsupported: bool,
        error: Option<String>,
    ) {
        let matches_submitted = self.search.submitted_query.as_deref() == Some(query)
            || (query.is_empty() && self.search.searching);
        if !matches_submitted {
            return;
        }
        self.search.searching = false;
        if unsupported {
            self.search.local_fallback = true;
            self.search.error = None;
            self.search.results = self.local_open_chat_hits(query);
        } else {
            self.search.local_fallback = false;
            self.search.error = error;
            self.search.results = results;
        }
        self.clamp_search_cursor();
    }

    /// Searches the currently open conversation's loaded messages locally when `imsg` does not
    /// support full-history `messages.search`.
    fn local_open_chat_hits(&self, needle: &str) -> Vec<SearchHitView> {
        let Some(conversation) = &self.conversation else {
            return Vec::new();
        };
        if needle.is_empty() {
            return Vec::new();
        }
        conversation
            .messages
            .iter()
            .rev()
            .filter(|msg| message_matches(msg, conversation.is_group, needle))
            .filter_map(|msg| {
                let MessageKey::Row(message_id) = msg.key else {
                    return None;
                };
                let text = match &msg.body {
                    Body::Text(text) if !text.trim().is_empty() => text.clone(),
                    Body::Text(_) => {
                        if let Some(ReplyView::Quote(quote)) = &msg.reply
                            && !find_matches(quote, needle).is_empty()
                        {
                            quote.clone()
                        } else if let Some(att) = msg
                            .attachments
                            .iter()
                            .find(|a| !find_matches(&a.name, needle).is_empty())
                        {
                            att.name.clone()
                        } else {
                            String::new()
                        }
                    }
                    _ => return None,
                };
                Some(SearchHitView {
                    chat_id: conversation.chat_id,
                    chat_title: conversation.title.clone(),
                    message_id,
                    sender: msg.sender.clone(),
                    from_me: msg.from_me,
                    text,
                    at: msg.at,
                })
            })
            .collect()
    }

    fn on_open_chat_failed(&mut self, chat_id: i64) {
        self.pending_direct_to = None;
        if self.opened == Some(chat_id) {
            self.opened = self.conversation.as_ref().map(|c| c.chat_id);
        }
        if self
            .pending_search_jump
            .as_ref()
            .is_some_and(|(cid, ..)| *cid == chat_id)
        {
            self.pending_search_jump = None;
            self.active_message_search = None;
            self.message_search_match = None;
        }
        if self.pending_recenter.is_some_and(|(cid, _)| cid == chat_id) {
            self.pending_recenter = None;
        }
        if self.pending_jump_to_latest == Some(chat_id) {
            self.pending_jump_to_latest = None;
        }
        self.activity = Some(Activity {
            message_id: 0,
            index: 0,
            name: String::new(),
            state: ActivityState::ChatUnavailable,
        });
    }

    /// The chats currently visible after applying `known_only`. Every chat-list navigation,
    /// click, scroll, and draw goes through this list.
    #[must_use]
    pub(crate) fn visible_chats(&self) -> Vec<&ChatView> {
        self.chats
            .iter()
            .filter(|chat| !self.known_only || chat.known_contact)
            .collect()
    }

    /// The currently selected visible chat's id, if any.
    pub(crate) fn selected_chat_id(&self) -> Option<i64> {
        self.visible_chats()
            .get(self.chat_cursor)
            .map(|chat| chat.id)
    }

    /// Keeps `chat_cursor` anchored on `selected` when it remains visible, else clamps to the
    /// visible range.
    pub(crate) fn reanchor_chat_cursor(&mut self, selected: Option<i64>) {
        let visible = self.visible_chats();
        let last = visible.len().saturating_sub(1);
        self.chat_cursor = selected
            .and_then(|id| visible.iter().position(|chat| chat.id == id))
            .unwrap_or(self.chat_cursor.min(last));
        self.list_offset = self.list_offset.min(last);
    }

    /// Indices into `conversation.messages` that match the active post-jump message search query.
    #[must_use]
    pub(crate) fn message_search_matches(&self) -> Vec<usize> {
        let Some(needle) = self
            .active_message_search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Vec::new();
        };
        let Some(conversation) = &self.conversation else {
            return Vec::new();
        };
        conversation
            .messages
            .iter()
            .enumerate()
            .filter(|(_, msg)| message_matches(msg, conversation.is_group, needle))
            .map(|(index, _)| index)
            .collect()
    }

    /// Returns `(loaded_parent, chronological_replies)` for the currently open thread, if any.
    #[must_use]
    pub(crate) fn thread_messages(&self) -> (Option<&MessageView>, Vec<&MessageView>) {
        let Some(thread_id) = self.thread.open_thread_id.as_deref() else {
            return (None, Vec::new());
        };
        let Some(conversation) = &self.conversation else {
            return (None, Vec::new());
        };
        collect_thread_messages(&conversation.messages, thread_id)
    }

    /// Number of projected messages (`[parent?, reply_0, ...]`) in the open thread.
    #[must_use]
    pub(crate) fn thread_projected_len(&self) -> usize {
        let (parent, replies) = self.thread_messages();
        usize::from(parent.is_some()) + replies.len()
    }

    /// The message currently selected inside the open thread overlay.
    #[must_use]
    pub(crate) fn selected_thread_message(&self) -> Option<&MessageView> {
        let (parent, replies) = self.thread_messages();
        match (parent, self.thread.cursor) {
            (Some(p), 0) => Some(p),
            (Some(_), idx) => replies.get(idx - 1).copied(),
            (None, idx) => replies.get(idx).copied(),
        }
    }

    /// Opens the read-only thread overlay for `thread_id`, focusing `focus_key` when present.
    pub(crate) fn open_thread(&mut self, thread_id: String, focus_key: Option<MessageKey>) {
        let Some(conversation) = &self.conversation else {
            return;
        };
        let (parent, replies) = collect_thread_messages(&conversation.messages, &thread_id);
        if replies.is_empty() {
            return;
        }
        let projected: Vec<MessageKey> = parent
            .into_iter()
            .chain(replies)
            .map(|msg| msg.key)
            .collect();
        let cursor = focus_key
            .and_then(|key| projected.iter().position(|&mk| mk == key))
            .unwrap_or_else(|| projected.len().saturating_sub(1));
        self.clear_vim_pending();
        self.thread = ThreadState {
            open_thread_id: Some(thread_id),
            cursor,
            scroll_from_bottom: 0,
            scroll_anchor: None,
            reveal_cursor: true,
        };
    }

    /// Closes the read-only thread overlay.
    pub(crate) fn close_thread(&mut self) {
        if self.thread.open_thread_id.is_some() {
            self.thread = ThreadState::default();
            self.clear_vim_pending();
        }
    }

    fn sync_thread_after_conversation_update(&mut self, previous: Option<&ConversationView>) {
        let Some(thread_id) = self.thread.open_thread_id.clone() else {
            return;
        };
        let same_chat = matches!(
            (previous, &self.conversation),
            (Some(old), Some(new)) if old.chat_id == new.chat_id
        );
        if !same_chat {
            self.close_thread();
            return;
        }
        let prev_key = previous.and_then(|old| {
            let (parent, replies) = collect_thread_messages(&old.messages, &thread_id);
            parent
                .into_iter()
                .chain(replies)
                .nth(self.thread.cursor)
                .map(|msg| msg.key)
        });
        let (parent, replies) = self.thread_messages();
        if replies.is_empty() {
            self.close_thread();
            return;
        }
        let projected: Vec<MessageKey> = parent
            .into_iter()
            .chain(replies)
            .map(|msg| msg.key)
            .collect();
        self.thread.cursor = prev_key
            .and_then(|key| projected.iter().position(|&mk| mk == key))
            .unwrap_or_else(|| self.thread.cursor.min(projected.len() - 1));
        if self.thread.scroll_from_bottom == 0 {
            self.thread.scroll_anchor = None;
        }
    }

    /// Keeps the cursor on the same chat as the list reorders: an index would land on whichever
    /// chat moved into its place.
    fn set_chats(&mut self, chats: Vec<ChatView>) {
        let selected = self.selected_chat_id();
        self.chats = chats;
        self.reanchor_chat_cursor(selected);
        self.clamp_search_cursor();
        self.clamp_new_chat_cursor();
    }

    fn set_direct(&mut self, next: Option<DirectConversationView>) {
        self.close_thread();
        let was_same = match (&self.direct, &next) {
            (Some(old), Some(new)) => old.to == new.to,
            _ => false,
        };
        match (&self.direct, &next, self.message_cursor) {
            (Some(old), Some(new), cursor) if old.to == new.to => {
                self.message_cursor = cursor.and_then(|cursor| {
                    let key = old.messages.get(cursor).map(|message| message.key);
                    key.and_then(|key| new.messages.iter().position(|m| m.key == key))
                        .or_else(|| new.messages.len().checked_sub(1).map(|l| cursor.min(l)))
                });
            }
            (_, Some(_), _) => {
                self.opened = None;
                self.pending_direct_to = None;
                self.message_cursor = None;
                self.center_cursor = false;
                self.reveal_loading_older = false;
                self.reveal_loading_newer = false;
                self.scroll_from_bottom = 0;
                self.scroll_anchor = None;
                self.newer_asked = None;
                self.older_asked = None;
                self.seen_newest = None;
                self.pending_recenter = None;
                self.pending_jump_to_latest = None;
                self.active_message_search = None;
                self.message_search_match = None;
                self.pending_search_jump = None;
                self.clear_vim_pending();
                self.insert_undo_saved = false;
            }
            (Some(old), None, _) => {
                if self.opened.is_none() {
                    self.pending_direct_to = Some(old.to.clone());
                }
            }
            (None, None, _) => {}
        }
        let can_send = next.as_ref().is_some_and(|d| d.can_send);
        self.direct = next;
        self.match_local_sent_attachments();
        if !was_same && self.direct.is_some() {
            self.initial_open_attempted = true;
            if can_send && !self.read_only {
                self.focus = Focus::Compose;
                self.vim_mode = VimMode::Insert;
                self.clear_vim_pending();
                self.insert_undo_saved = false;
            } else {
                self.focus = Focus::Messages;
            }
        }
    }

    /// Keeps the cursor on the same message as older ones load above it. Another chat opens at
    /// its newest message with nothing selected.
    fn set_conversation(&mut self, next: Option<ConversationView>) {
        let previous = self.conversation.take();
        match (&previous, &next, self.message_cursor) {
            (Some(old), Some(new), cursor) if old.chat_id == new.chat_id => {
                if self.pending_jump_to_latest == Some(new.chat_id) && !new.has_newer {
                    self.pending_jump_to_latest = None;
                    self.scroll_from_bottom = 0;
                    self.scroll_anchor = None;
                    self.message_cursor = None;
                    self.reveal_loading_older = false;
                    self.reveal_loading_newer = false;
                } else {
                    self.message_cursor = cursor.and_then(|cursor| {
                        let key = old.messages.get(cursor).map(|message| message.key);
                        key.and_then(|key| new.messages.iter().position(|m| m.key == key))
                            .or_else(|| new.messages.len().checked_sub(1).map(|l| cursor.min(l)))
                    });
                    if !old.loading_older && new.loading_older && self.areas.oldest_on_screen {
                        self.reveal_loading_older = true;
                    } else if !new.loading_older {
                        self.reveal_loading_older = false;
                    }
                    if !old.loading_newer && new.loading_newer && self.areas.newest_on_screen {
                        self.reveal_loading_newer = true;
                    } else if !new.loading_newer {
                        self.reveal_loading_newer = false;
                    }
                }
            }
            _ => {
                self.message_cursor = None;
                self.center_cursor = false;
                self.reveal_loading_older = false;
                self.reveal_loading_newer = false;
                self.scroll_from_bottom = 0;
                self.scroll_anchor = None;
                self.newer_asked = None;
                self.pending_recenter = None;
                self.pending_jump_to_latest = None;
                self.clear_vim_pending();
                self.insert_undo_saved = false;
                let keep_jump = next.as_ref().is_some_and(|new| {
                    self.pending_search_jump
                        .as_ref()
                        .is_some_and(|(cid, ..)| *cid == new.chat_id)
                });
                if !keep_jump {
                    self.active_message_search = None;
                    self.message_search_match = None;
                    self.pending_search_jump = None;
                }
            }
        }
        self.conversation = next;
        self.sync_thread_after_conversation_update(previous.as_ref());
        if let Some(chat_id) = self.conversation.as_ref().map(|conv| conv.chat_id) {
            self.sync_direct_transition(chat_id);
        }
        self.match_local_sent_attachments();
        self.apply_pending_search_jump();
        if let Some((chat_id, key)) = self.pending_recenter
            && let Some(conversation) = &self.conversation
            && conversation.chat_id == chat_id
            && !conversation.loading_newer
        {
            self.pending_recenter = None;
            if let Some(idx) = conversation.messages.iter().position(|m| m.key == key) {
                self.message_cursor = Some(idx);
                self.reveal_cursor = true;
                self.center_cursor = true;
                self.scroll_anchor = None;
            }
        }
        self.sync_message_search_match();
        if self.images_enabled() {
            self.record_preview_failures(previous.as_ref());
        }
        if let Some(images) = &mut self.images {
            let failures = images.sync_conversation(self.conversation.as_ref());
            for ((message_id, index), reason) in failures {
                self.set_preview_failed(message_id, index, reason);
            }
        }
    }

    fn sync_direct_transition(&mut self, chat_id: i64) {
        let transitioned_from = self
            .direct
            .take()
            .map(|d| d.to)
            .or_else(|| self.pending_direct_to.take());
        if transitioned_from.is_some() || self.opened.is_none() {
            self.opened = Some(chat_id);
            if let Some(pos) = self
                .visible_chats()
                .iter()
                .position(|chat| chat.id == chat_id)
            {
                self.chat_cursor = pos;
            }
        }
        if let Some(to) = transitioned_from {
            if let Some(draft) = self.direct_drafts.remove(&to)
                && !draft.text().is_empty()
            {
                self.drafts.entry(chat_id).or_insert(draft);
            }
            if let Some(staged) = self
                .staged_attachments
                .remove(&ComposeTarget::Direct(to.clone()))
            {
                self.staged_attachments
                    .entry(ComposeTarget::Chat(chat_id))
                    .or_insert(staged);
            }
            for (target, _, _) in &mut self.pending_sent_attachments {
                if matches!(target, ComposeTarget::Direct(t) if handles_match(t, &to)) {
                    *target = ComposeTarget::Chat(chat_id);
                }
            }
            if matches!(
                &self.pending_clipboard_target,
                Some(ComposeTarget::Direct(t)) if handles_match(t, &to)
            ) {
                self.pending_clipboard_target = Some(ComposeTarget::Chat(chat_id));
            }
        }
    }

    fn record_preview_failures(&mut self, previous: Option<&ConversationView>) {
        let Some(new) = &self.conversation else {
            return;
        };
        let old_by_id: HashMap<i64, &[AttachmentView]> = previous
            .filter(|old| old.chat_id == new.chat_id)
            .map_or_default(|old| {
                old.messages
                    .iter()
                    .filter_map(|message| match message.key {
                        MessageKey::Row(id) => Some((id, message.attachments.as_slice())),
                        MessageKey::Local(_) => None,
                    })
                    .collect()
            });

        let mut failures = Vec::new();
        for message in &new.messages {
            let MessageKey::Row(message_id) = message.key else {
                continue;
            };
            let old_atts = old_by_id.get(&message_id).copied().unwrap_or(&[]);
            for (index, att) in message.attachments.iter().enumerate() {
                if att.kind == AttachmentKind::Photo
                    && let PreviewState::Failed(reason) = &att.preview
                    && old_atts.get(index).is_none_or(|prev| {
                        prev.kind != AttachmentKind::Photo || prev.preview != att.preview
                    })
                {
                    failures.push((message_id, index, att.name.clone(), reason.clone()));
                }
            }
        }
        for (message_id, index, name, reason) in failures {
            self.activity = Some(Activity {
                message_id,
                index,
                name,
                state: ActivityState::PreviewFailed(reason),
            });
        }
    }

    fn attachment_name(&self, message_id: i64, index: usize) -> String {
        self.conversation
            .iter()
            .flat_map(|conversation| &conversation.messages)
            .find(|message| message.key == MessageKey::Row(message_id))
            .and_then(|message| message.attachments.get(index))
            .map_or_else(
                || "attachment".to_owned(),
                |attachment| attachment.name.clone(),
            )
    }

    fn set_preview_failed(&mut self, message_id: i64, index: usize, reason: String) {
        let name = self.attachment_name(message_id, index);
        self.activity = Some(Activity {
            message_id,
            index,
            name,
            state: ActivityState::PreviewFailed(reason),
        });
    }

    fn attachment(&mut self, message_id: i64, index: usize, state: AttachmentState) {
        let name = match self.activity.take() {
            Some(activity) if activity.message_id == message_id && activity.index == index => {
                activity.name
            }
            _ => self.attachment_name(message_id, index),
        };
        self.activity = Some(Activity {
            message_id,
            index,
            name,
            state: ActivityState::Attachment(state),
        });
    }

    /// When a chat opened from a global search hit receives its messages, highlight the search
    /// query and jump to the hit message (or the first matching message if it is on an older page).
    pub(crate) fn apply_pending_search_jump(&mut self) {
        let Some((chat_id, message_id, at, query)) = self.pending_search_jump.clone() else {
            return;
        };
        let Some(conversation) = &self.conversation else {
            return;
        };
        if conversation.chat_id != chat_id {
            return;
        }
        if self.active_message_search.as_deref() != Some(query.as_str()) {
            self.active_message_search = (!query.is_empty()).then_some(query);
        }
        if let Some(msg_idx) = conversation
            .messages
            .iter()
            .position(|m| m.key == MessageKey::Row(message_id))
        {
            let loading_newer = conversation.loading_newer;
            self.pending_search_jump = None;
            self.message_cursor = Some(msg_idx);
            self.reveal_cursor = true;
            self.center_cursor = true;
            self.scroll_anchor = None;
            if loading_newer {
                self.pending_recenter = Some((chat_id, MessageKey::Row(message_id)));
            }
            let matches = self.message_search_matches();
            self.message_search_match = matches.iter().position(|&idx| idx == msg_idx);
            return;
        }
        if conversation.loading_newer {
            return;
        }
        if conversation.messages.is_empty() {
            if !conversation.has_newer {
                self.pending_search_jump = None;
            }
            return;
        }
        self.pending_search_jump = None;
        let matches = self.message_search_matches();
        if let Some(&first_idx) = matches.first() {
            self.message_cursor = Some(first_idx);
            self.reveal_cursor = true;
            self.center_cursor = true;
            self.scroll_anchor = None;
            self.message_search_match = Some(0);
        } else if let Some((closest_idx, _)) = conversation
            .messages
            .iter()
            .enumerate()
            .min_by_key(|(_, m)| m.at.duration_since(at).abs())
        {
            self.message_cursor = Some(closest_idx);
            self.reveal_cursor = true;
            self.center_cursor = true;
            self.scroll_anchor = None;
            self.message_search_match = None;
        } else {
            self.message_search_match = None;
        }
    }

    /// Keeps `message_search_match` aligned with the current conversation's matching messages.
    fn sync_message_search_match(&mut self) {
        let matches = self.message_search_matches();
        if matches.is_empty() {
            self.message_search_match = None;
            return;
        }
        if let Some(cursor) = self.message_cursor
            && let Some(pos) = matches.iter().position(|&idx| idx == cursor)
        {
            self.message_search_match = Some(pos);
            return;
        }
        self.message_search_match = self
            .message_search_match
            .map(|pos| pos.min(matches.len() - 1));
    }
}

/// Whether `s` is a syntactically valid 1:1 direct-chat handle: an email with one `@` and
/// non-empty local/domain parts (no whitespace or control chars), or a phone-like string with at
/// least 3 ASCII digits and only phone punctuation.
#[must_use]
pub(crate) fn is_valid_direct_handle(s: &str) -> bool {
    if s.chars().any(char::is_control) {
        return false;
    }
    let s = s.trim();
    if s.is_empty() {
        return false;
    }
    if let Some((local, domain)) = s.split_once('@') {
        return !local.is_empty()
            && !domain.is_empty()
            && !domain.contains('@')
            && !s.chars().any(char::is_whitespace);
    }
    let mut digits = 0usize;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if !matches!(ch, '+' | '-' | '(' | ')' | '.' | ' ') {
            return false;
        }
    }
    digits >= 3
}

/// Whether an existing 1:1 `chat` has a handle matching `input`. Uses the handle embedded in
/// `chat.guid` (`<service>;-;<handle>`) when present so contact-name words containing digits (like
/// `"Unit 404"`) cannot produce false handle matches; falls back to `chat.title` otherwise.
fn chat_matches_handle(chat: &ChatView, input: &str) -> bool {
    if chat.is_group {
        return false;
    }
    if let Some((_, handle)) = chat.guid.rsplit_once(";-;") {
        return handles_match(handle, input);
    }
    handles_match(&chat.title, input)
}

fn message_matches(message: &MessageView, is_group: bool, needle: &str) -> bool {
    let Body::Text(text) = &message.body else {
        return false;
    };
    if !find_matches(text, needle).is_empty() {
        return true;
    }
    if is_group
        && !message.from_me
        && message
            .sender
            .as_deref()
            .is_some_and(|s| !find_matches(s, needle).is_empty())
    {
        return true;
    }
    if let Some(ReplyView::Quote(quote)) = &message.reply
        && !find_matches(quote, needle).is_empty()
    {
        return true;
    }
    message
        .attachments
        .iter()
        .any(|att| !find_matches(&att.name, needle).is_empty())
}

fn collect_thread_messages<'a>(
    messages: &'a [MessageView],
    thread_id: &str,
) -> (Option<&'a MessageView>, Vec<&'a MessageView>) {
    let mut parent = None;
    let mut replies = Vec::new();
    for msg in messages {
        if msg.thread_id.as_deref() == Some(thread_id) {
            if msg.reply.is_none() {
                if parent.is_none() {
                    parent = Some(msg);
                }
            } else {
                replies.push(msg);
            }
        }
    }
    (parent, replies)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use tapback_core::session::{
        Action, AttachmentKind, AttachmentState, AttachmentView, Event, LinkState, MessageKey,
        Notice, PreviewState,
    };

    use super::{ActivityState, App, Focus};
    use crate::test_support::{
        app, app_with_images, at, chat, conversation, finish_decodes, message, mine, now, photo,
    };

    fn chats(app: &mut App, ids: &[i64]) {
        let chats = ids
            .iter()
            .map(|&id| chat(id, &format!("Chat {id}")))
            .collect();
        app.on_session(Event::Chats(chats));
    }

    fn open(app: &mut App, chat_id: i64, ids: &[i64]) {
        let messages = ids.iter().map(|&id| message(id, "words")).collect();
        app.on_session(Event::Conversation(Some(conversation(chat_id, messages))));
    }

    fn attachment(message_id: i64, index: usize, state: AttachmentState) -> Event {
        Event::Attachment {
            message_id,
            index,
            state,
        }
    }

    #[test]
    fn starts_on_the_list_while_connecting() {
        let app = App::new(true, false);
        assert_eq!(app.focus, Focus::List);
        assert_eq!(app.link, LinkState::Connecting);
        assert!(app.read_only);
        assert!(!app.mouse);
        assert!(!app.should_quit());
    }

    #[test]
    fn the_chat_cursor_follows_its_chat_when_the_list_reorders() {
        let mut app = App::new(false, true);
        chats(&mut app, &[1, 2, 3]);
        app.chat_cursor = 1;
        chats(&mut app, &[3, 1, 2]);
        assert_eq!(app.chat_cursor, 2);
    }

    #[test]
    fn the_chat_cursor_stays_in_the_list_when_its_chat_goes() {
        let mut app = App::new(false, true);
        chats(&mut app, &[1, 2, 3]);
        app.chat_cursor = 2;
        chats(&mut app, &[1, 2]);
        assert_eq!(app.chat_cursor, 1);
        chats(&mut app, &[]);
        assert_eq!(app.chat_cursor, 0);
    }

    #[test]
    fn the_message_cursor_follows_its_message_when_older_ones_load() {
        let mut app = App::new(false, true);
        open(&mut app, 7, &[10, 11]);
        app.message_cursor = Some(1);
        app.scroll_from_bottom = 4;
        open(&mut app, 7, &[8, 9, 10, 11]);
        assert_eq!(app.message_cursor, Some(3));
        assert_eq!(app.scroll_from_bottom, 4);
    }

    #[test]
    fn a_message_cursor_whose_message_goes_stays_in_range() {
        let mut app = App::new(false, true);
        let mut sending = mine(0, "on my way");
        sending.key = MessageKey::Local(1);
        let messages = vec![message(10, "a"), sending];
        app.on_session(Event::Conversation(Some(conversation(7, messages))));
        app.message_cursor = Some(1);
        open(&mut app, 7, &[10, 12]);
        assert_eq!(app.message_cursor, Some(1));
        open(&mut app, 7, &[]);
        assert_eq!(app.message_cursor, None);
    }

    #[test]
    fn another_chat_opens_at_the_bottom_with_nothing_selected() {
        let mut app = App::new(false, true);
        open(&mut app, 7, &[10, 11]);
        app.message_cursor = Some(0);
        app.scroll_from_bottom = 5;
        open(&mut app, 8, &[20]);
        assert_eq!((app.message_cursor, app.scroll_from_bottom), (None, 0));
        app.message_cursor = Some(0);
        app.on_session(Event::Conversation(None));
        assert_eq!(app.conversation, None);
        assert_eq!(app.message_cursor, None);
    }

    #[test]
    fn attachment_activity_keeps_the_newest() {
        let mut app = App::new(false, true);
        let mut files = message(10, "");
        files.attachments = ["a.jpg", "b.pdf"]
            .map(|name| AttachmentView {
                kind: AttachmentKind::File,
                name: name.to_owned(),
                bytes: None,
                preview: PreviewState::None,
            })
            .to_vec();
        app.on_session(Event::Conversation(Some(conversation(7, vec![files]))));
        let shown = |app: &App| {
            app.activity
                .as_ref()
                .map(|activity| (activity.name.clone(), activity.state.clone()))
        };
        let started = AttachmentState::Fetching {
            done: 0,
            total: Some(100),
        };
        app.on_session(attachment(10, 0, started.clone()));
        assert_eq!(
            shown(&app),
            Some((
                "a.jpg".to_owned(),
                ActivityState::Attachment(started.clone())
            ))
        );
        app.on_session(attachment(10, 1, AttachmentState::Opened));
        assert_eq!(
            shown(&app),
            Some((
                "b.pdf".to_owned(),
                ActivityState::Attachment(AttachmentState::Opened)
            ))
        );
        app.on_session(attachment(10, 0, started));
        // Closing the chat does not lose the name of an attachment still opening.
        app.on_session(Event::Conversation(None));
        app.on_session(attachment(10, 0, AttachmentState::Opened));
        assert_eq!(
            shown(&app),
            Some((
                "a.jpg".to_owned(),
                ActivityState::Attachment(AttachmentState::Opened)
            ))
        );
        app.on_session(attachment(99, 0, AttachmentState::Opened));
        assert_eq!(
            shown(&app),
            Some((
                "attachment".to_owned(),
                ActivityState::Attachment(AttachmentState::Opened)
            ))
        );
    }

    #[test]
    fn link_states_and_notices_are_kept_with_their_times() {
        let mut app = app();
        let reconnecting = LinkState::Reconnecting {
            attempt: 2,
            retry_in: Duration::from_secs(4),
        };
        app.on_session(Event::Link(reconnecting.clone()));
        assert_eq!(app.link, reconnecting);
        assert_eq!(app.retry_at, Some(at("2026-12-09T15:00:04Z")));
        app.on_session(Event::Link(LinkState::Reconnecting {
            attempt: 3,
            retry_in: Duration::ZERO,
        }));
        assert_eq!(app.retry_at, None);
        app.on_session(Event::Notice(Notice::ContactsUnavailable));
        assert_eq!(app.notices, [(Notice::ContactsUnavailable, now())]);
    }

    #[test]
    fn notices_are_kept_one_per_kind() {
        let mut app = app();
        app.on_session(Event::Notice(Notice::DatabaseUnavailable));
        app.on_session(Event::Notice(Notice::ContactsUnavailable));
        app.clock = || at("2026-12-09T15:05:00Z");
        app.on_session(Event::Notice(Notice::DatabaseUnavailable));
        assert_eq!(
            app.notices,
            [
                (Notice::ContactsUnavailable, now()),
                (Notice::DatabaseUnavailable, at("2026-12-09T15:05:00Z")),
            ]
        );
    }

    #[test]
    fn a_new_link_clears_the_notices_it_settles() {
        let mut app = app();
        for (notice, kept) in [
            (Notice::DatabaseUnavailable, false),
            (Notice::SendBlocked, false),
            (Notice::ContactsUnavailable, true),
        ] {
            app.on_session(Event::Notice(notice));
            app.on_session(Event::Link(LinkState::Reconnecting {
                attempt: 1,
                retry_in: Duration::ZERO,
            }));
            assert_eq!(
                app.notices.len(),
                1,
                "{notice:?} cleared before the link was back"
            );
            app.on_session(Event::Link(LinkState::Connected));
            assert_eq!(!app.notices.is_empty(), kept, "{notice:?}");
        }
    }

    #[test]
    fn the_end_of_the_session_quits() {
        let mut app = App::new(false, true);
        app.on_session(Event::Ended { fatal: None });
        assert!(app.should_quit());
    }

    #[test]
    fn images_lifecycle_and_preview_failure_activity() {
        let mut plain = App::new(false, true);
        assert!(!plain.images_enabled());
        assert_eq!(plain.visible_decode_jobs(), []);
        assert_eq!(plain.take_kitty_deletes(), None);
        assert!(!plain.take_clear_screen());
        plain.retransmit_images();
        plain.close_images();

        let mut failed_msg = message(1, "");
        let mut failed_photo = photo("ignored.jpg");
        failed_photo.preview = PreviewState::Failed("sips failed".to_owned());
        failed_msg.attachments.push(failed_photo);
        plain.on_session(Event::Conversation(Some(conversation(1, vec![failed_msg]))));
        assert_eq!(plain.activity, None);

        let (mut app, backend) = app_with_images();
        assert!(app.images_enabled());

        let ok_path = PathBuf::from("/tmp/ok.jpg");
        let bad_header = PathBuf::from("/tmp/bad_header.jpg");
        backend.set_dimensions(&bad_header, Err("truncated header"));
        let bad_decode = PathBuf::from("/tmp/bad_decode.jpg");
        backend.set_prepare_error(&bad_decode, "corrupt scan");

        let mut msg1 = message(10, "photos");
        let mut p0 = photo("ok.jpg");
        p0.preview = PreviewState::Ready(ok_path);
        let mut p1 = photo("loading.jpg");
        p1.preview = PreviewState::Loading;
        msg1.attachments = vec![p0, p1];

        app.on_session(Event::Conversation(Some(conversation(1, vec![msg1]))));
        assert_eq!(app.visible_decode_jobs().len(), 1);
        assert_eq!(app.activity, None);

        // Preview transitioning to Failed sets activity, and repeated sync does not overwrite
        // newer activity.
        let mut msg1_fail = message(10, "photos");
        let mut p0 = photo("ok.jpg");
        p0.preview = PreviewState::Ready(PathBuf::from("/tmp/ok.jpg"));
        let mut p1_fail = photo("loading.jpg");
        p1_fail.preview = PreviewState::Failed("sips failed".to_owned());
        msg1_fail.attachments = vec![p0, p1_fail];
        app.scroll_anchor = Some((MessageKey::Row(10), 0));
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![msg1_fail.clone()],
        ))));
        assert_eq!(app.scroll_anchor, Some((MessageKey::Row(10), 0)));
        assert_eq!(
            app.activity.as_ref().map(|a| (&a.name, &a.state)),
            Some((
                &"loading.jpg".to_owned(),
                &ActivityState::PreviewFailed("sips failed".to_owned())
            ))
        );

        app.on_session(attachment(10, 1, AttachmentState::Opened));
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![msg1_fail, message(11, "later")],
        ))));
        assert_eq!(
            app.activity.as_ref().map(|a| &a.state),
            Some(&ActivityState::Attachment(AttachmentState::Opened))
        );

        // Local header failure in sync_conversation sets PreviewFailed activity.
        let mut msg2 = message(12, "");
        let mut p_hdr = photo("hdr.jpg");
        p_hdr.preview = PreviewState::Ready(bad_header);
        let mut p_dec = photo("dec.jpg");
        p_dec.preview = PreviewState::Ready(bad_decode);
        msg2.attachments = vec![p_hdr, p_dec];
        app.on_session(Event::Conversation(Some(conversation(2, vec![msg2]))));
        assert_eq!(app.scroll_anchor, None);
        assert_eq!(
            app.activity.as_ref().map(|a| (&a.name, &a.state)),
            Some((
                &"hdr.jpg".to_owned(),
                &ActivityState::PreviewFailed("truncated header".to_owned())
            ))
        );

        // Background decode failure in on_image_decoded sets PreviewFailed activity.
        finish_decodes(&mut app, &backend);
        assert_eq!(
            app.activity.as_ref().map(|a| (&a.name, &a.state)),
            Some((
                &"dec.jpg".to_owned(),
                &ActivityState::PreviewFailed("corrupt scan".to_owned())
            ))
        );

        // Closing chat / images clears scroll_anchor and store.
        app.scroll_anchor = Some((MessageKey::Row(12), 1));
        app.on_session(Event::Conversation(None));
        assert_eq!(app.scroll_anchor, None);
        app.close_images();
    }

    #[test]
    fn visible_chats_and_search_chat_matches_filter_and_reanchor() {
        use crate::test_support::unknown_chat;

        let mut app = app();
        let mut alex = chat(1, "Alex Example");
        alex.search_terms = "+15555550101 Alex Example".to_owned();
        let sam = unknown_chat(2, "sam@example.com");
        let mut jordan = chat(3, "Jordan Example");
        jordan.search_terms = "+15555550103 Jordan Example".to_owned();
        app.on_session(Event::Chats(vec![
            alex.clone(),
            sam.clone(),
            jordan.clone(),
        ]));
        app.chat_cursor = 2; // Jordan

        app.known_only = true;
        app.reanchor_chat_cursor(Some(3));
        assert_eq!(
            app.visible_chats().iter().map(|c| c.id).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(app.chat_cursor, 1);

        // Reordering chats keeps cursor on Jordan within visible_chats().
        app.on_session(Event::Chats(vec![jordan.clone(), sam, alex]));
        assert_eq!(app.chat_cursor, 0);
        assert_eq!(app.selected_chat_id(), Some(3));

        // Unified search matches phone numbers in search_terms and includes chats hidden by
        // known_only.
        app.search.open = true;
        app.search.query.insert("5550101");
        assert_eq!(
            app.search_chat_matches()
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            [1]
        );
        app.search.query = crate::compose::Draft::default();
        app.search.query.insert("sam@");
        assert_eq!(
            app.search_chat_matches()
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            [2]
        );
    }

    #[test]
    fn contacts_loading_and_search_results_fallback_and_pending_jump() {
        use crate::test_support::search_hit;
        use tapback_core::session::{Body, ReplyView};

        let mut app = app();
        app.on_session(Event::ContactsLoading(true));
        assert!(app.contacts_loading);
        app.on_session(Event::ContactsLoading(false));
        assert!(!app.contacts_loading);

        // Stale SearchResults whose query does not match submitted_query are ignored.
        app.search.submitted_query = Some("dinner".to_owned());
        app.search.searching = true;
        app.on_session(Event::SearchResults {
            query: "old".to_owned(),
            results: vec![search_hit(1, "Alex Example", 10, "old text")],
            unsupported: false,
            error: None,
        });
        assert!(app.search.searching);
        assert_eq!(app.search.results, []);

        app.on_session(Event::SearchResults {
            query: "dinner".to_owned(),
            results: vec![search_hit(1, "Alex Example", 20, "dinner at seven")],
            unsupported: false,
            error: None,
        });
        assert!(!app.search.searching);
        assert!(!app.search.local_fallback);
        assert_eq!(app.search.results.len(), 1);

        // Deferred jump survives initial empty ConversationView and applies once messages load.
        app.pending_search_jump = Some((1, 20, now(), "dinner".to_owned()));
        let mut empty_view = conversation(1, Vec::new());
        empty_view.has_newer = true;
        app.on_session(Event::Conversation(Some(empty_view)));
        assert_eq!(app.active_message_search.as_deref(), Some("dinner"));
        assert!(app.pending_search_jump.is_some());

        let mut unsent = message(19, "dinner");
        unsent.body = Body::Unsent;
        let mut reply = message(21, "sounds good");
        reply.reply = Some(ReplyView::Quote("dinner plans".to_owned()));
        let mut att_msg = message(22, "");
        att_msg.attachments.push(photo("dinner_menu.jpg"));
        let mut quote_only = message(23, "");
        quote_only.reply = Some(ReplyView::Quote("dinner quote".to_owned()));
        let mut local_msg = mine(0, "dinner local");
        local_msg.key = MessageKey::Local(1);
        let mut group_view = conversation(
            1,
            vec![
                unsent,
                message(20, "dinner at seven"),
                reply,
                att_msg,
                quote_only,
                local_msg,
            ],
        );
        group_view.is_group = true;
        app.on_session(Event::Conversation(Some(group_view)));
        assert!(app.pending_search_jump.is_none());
        assert_eq!(app.message_cursor, Some(1));
        assert_eq!(app.message_search_matches(), [1, 2, 3, 4, 5]);
        assert_eq!(app.message_search_match, Some(0));

        // Unsupported full-history search falls back to the open conversation's loaded messages,
        // newest first, skipping unsent and unsaved local messages.
        app.search.submitted_query = Some("dinner".to_owned());
        app.search.searching = true;
        app.on_session(Event::SearchResults {
            query: "dinner".to_owned(),
            results: Vec::new(),
            unsupported: true,
            error: None,
        });
        assert!(!app.search.searching);
        assert!(app.search.local_fallback);
        assert_eq!(app.search.error, None);
        assert_eq!(
            app.search
                .results
                .iter()
                .map(|hit| (hit.message_id, hit.text.as_str()))
                .collect::<Vec<_>>(),
            [
                (23, "dinner quote"),
                (22, "dinner_menu.jpg"),
                (21, "sounds good"),
                (20, "dinner at seven"),
            ]
        );

        // Switching to a different chat clears active message search.
        app.on_session(Event::Conversation(Some(conversation(
            2,
            vec![message(1, "hi")],
        ))));
        assert_eq!(app.active_message_search, None);
        assert_eq!(app.message_search_match, None);

        // OpenChatFailed restores `opened`, clears pending jump, and records status activity.
        app.opened = Some(99);
        app.pending_search_jump = Some((99, 500, now(), "lunch".to_owned()));
        app.on_session(Event::OpenChatFailed { chat_id: 99 });
        assert_eq!(app.opened, Some(2));
        assert_eq!(app.pending_search_jump, None);
        assert_eq!(
            app.activity.as_ref().map(|a| &a.state),
            Some(&ActivityState::ChatUnavailable)
        );
    }

    #[test]
    fn pending_search_jump_centers_hit_and_recenters_after_initial_load_newer() {
        let mut app = app();
        app.pending_search_jump = Some((1, 50, at("2026-12-09T14:00:00Z"), "needle".to_owned()));

        // Backward anchored slice arrives with loading_newer=true, has_newer=true.
        let mut slice = conversation(1, vec![message(49, "before"), message(50, "needle hit")]);
        slice.has_newer = true;
        slice.loading_newer = true;
        app.on_session(Event::Conversation(Some(slice)));
        assert_eq!(app.message_cursor, Some(1));
        assert!(app.reveal_cursor);
        assert!(app.center_cursor);
        assert_eq!(app.scroll_anchor, None);
        assert_eq!(app.pending_search_jump, None);
        assert_eq!(app.pending_recenter, Some((1, MessageKey::Row(50))));

        // Case 1: newer batch finishes with has_newer still true.
        app.reveal_cursor = false;
        app.center_cursor = false;
        app.scroll_anchor = Some((MessageKey::Row(49), 2));
        let mut settled_mid = conversation(
            1,
            vec![
                message(49, "before"),
                message(50, "needle hit"),
                message(51, "after"),
            ],
        );
        settled_mid.has_newer = true;
        settled_mid.loading_newer = false;
        app.on_session(Event::Conversation(Some(settled_mid)));
        assert_eq!(app.message_cursor, Some(1));
        assert!(app.reveal_cursor);
        assert!(app.center_cursor);
        assert_eq!(app.scroll_anchor, None);
        assert_eq!(app.pending_recenter, None);

        // Case 2: near-tail hit where has_newer flips false when loading_newer finishes.
        app.pending_search_jump = Some((2, 90, at("2026-12-09T14:00:00Z"), "tail".to_owned()));
        let mut tail_slice = conversation(2, vec![message(89, "prev"), message(90, "tail hit")]);
        tail_slice.has_newer = true;
        tail_slice.loading_newer = true;
        app.on_session(Event::Conversation(Some(tail_slice)));
        assert_eq!(app.pending_recenter, Some((2, MessageKey::Row(90))));

        app.reveal_cursor = false;
        app.center_cursor = false;
        app.scroll_anchor = Some((MessageKey::Row(89), 1));
        let mut settled_tail = conversation(
            2,
            vec![
                message(89, "prev"),
                message(90, "tail hit"),
                message(91, "latest"),
            ],
        );
        settled_tail.has_newer = false;
        settled_tail.loading_newer = false;
        app.on_session(Event::Conversation(Some(settled_tail)));
        assert_eq!(app.message_cursor, Some(1));
        assert!(app.reveal_cursor);
        assert!(app.center_cursor);
        assert_eq!(app.scroll_anchor, None);
        assert_eq!(app.pending_recenter, None);
    }

    #[test]
    fn pending_search_jump_falls_back_to_nearest_timestamp_when_hit_missing() {
        let mut app = app();
        let target_at = at("2026-12-09T14:05:00Z");
        app.pending_search_jump = Some((1, 999, target_at, "missing".to_owned()));

        let mut early = message(10, "early");
        early.at = at("2026-12-09T14:00:00Z");
        let mut closest = message(11, "closest");
        closest.at = at("2026-12-09T14:04:30Z");
        let mut later = message(12, "later");
        later.at = at("2026-12-09T14:10:00Z");

        // While loading_newer=true, missing hit keeps pending_search_jump waiting.
        let mut loading_view = conversation(1, vec![early.clone(), closest.clone(), later.clone()]);
        loading_view.has_newer = true;
        loading_view.loading_newer = true;
        app.on_session(Event::Conversation(Some(loading_view)));
        assert!(app.pending_search_jump.is_some());

        // Once loading_newer=false with no text match, falls back to nearest timestamp.
        let mut settled = conversation(1, vec![early, closest, later]);
        settled.has_newer = true;
        settled.loading_newer = false;
        app.on_session(Event::Conversation(Some(settled)));
        assert_eq!(app.message_cursor, Some(1));
        assert!(app.reveal_cursor);
        assert!(app.center_cursor);
        assert_eq!(app.scroll_anchor, None);
        assert_eq!(app.pending_search_jump, None);
    }

    #[test]
    fn failed_search_jump_clears_active_message_search_on_previous_chat() {
        let mut app = app();
        open(&mut app, 2, &[10, 11]);
        app.opened = Some(99);
        app.active_message_search = Some("lunch".to_owned());
        app.message_search_match = Some(0);
        app.pending_search_jump = Some((99, 500, now(), "lunch".to_owned()));
        app.pending_jump_to_latest = Some(99);

        app.on_session(Event::OpenChatFailed { chat_id: 99 });
        assert_eq!(app.opened, Some(2));
        assert_eq!(app.pending_search_jump, None);
        assert_eq!(app.pending_jump_to_latest, None);
        assert_eq!(app.active_message_search, None);
        assert_eq!(app.message_search_match, None);
        assert_eq!(
            app.activity.as_ref().map(|a| &a.state),
            Some(&ActivityState::ChatUnavailable)
        );
    }

    #[test]
    fn prefetch_candidates_prioritize_unread_then_neighbors_then_top_recent_within_cap() {
        let mut app = app();
        let list = (1..=12)
            .map(|id| {
                let mut item = chat(id, &format!("Chat {id}"));
                item.unread = matches!(id, 9 | 11);
                item
            })
            .collect();
        app.on_session(Event::Chats(list));
        app.opened = Some(5);
        app.chat_cursor = 4;

        assert_eq!(
            app.take_prefetch_action(),
            Some(Action::PrefetchChats {
                chat_ids: vec![9, 11, 4, 6, 1, 2, 3, 7],
            })
        );
        assert_eq!(app.take_prefetch_action(), None);

        app.chat_cursor = 6;
        assert_eq!(
            app.take_prefetch_action(),
            Some(Action::PrefetchChats {
                chat_ids: vec![9, 11, 6, 7, 8, 1, 2, 3],
            })
        );
    }

    #[test]
    fn prefetch_candidates_respect_known_only_and_emit_when_toggled() {
        use crate::test_support::unknown_chat;

        let mut empty = app();
        assert_eq!(empty.take_prefetch_action(), None);
        empty.on_session(Event::Chats(vec![chat(1, "Chat 1")]));
        empty.opened = Some(1);
        assert_eq!(empty.take_prefetch_action(), None);

        let mut app = app();
        let mut c2 = unknown_chat(2, "unknown-2@example.com");
        c2.unread = true;
        app.on_session(Event::Chats(vec![
            chat(1, "Chat 1"),
            c2,
            chat(3, "Chat 3"),
            unknown_chat(4, "unknown-4@example.com"),
            chat(5, "Chat 5"),
            unknown_chat(6, "unknown-6@example.com"),
        ]));
        app.opened = Some(1);
        app.chat_cursor = 0;
        app.known_only = true;

        assert_eq!(
            app.take_prefetch_action(),
            Some(Action::PrefetchChats {
                chat_ids: vec![3, 5],
            })
        );

        app.known_only = false;
        assert_eq!(
            app.take_prefetch_action(),
            Some(Action::PrefetchChats {
                chat_ids: vec![2, 3, 4, 5, 6],
            })
        );

        app.on_session(Event::Chats(vec![chat(1, "Chat 1")]));
        assert_eq!(
            app.take_prefetch_action(),
            Some(Action::PrefetchChats { chat_ids: vec![] })
        );
        assert_eq!(app.take_prefetch_action(), None);
    }

    #[test]
    fn new_chat_modal_filters_existing_one_on_one_chats_and_offers_valid_handle_entry() {
        use super::NewChatTarget;

        let mut app = app();
        let mut alex = chat(1, "Alex Example");
        alex.guid = "iMessage;-;+15555550101".to_owned();
        alex.search_terms = "+15555550101 Alex Example".to_owned();
        let mut group = chat(2, "Weekend plans");
        group.is_group = true;
        group.search_terms = "Weekend plans +15555550101 +15555550102".to_owned();
        let mut sam = chat(3, "sam@example.com");
        sam.guid = "iMessage;-;sam@example.com".to_owned();
        sam.search_terms = "sam@example.com".to_owned();
        app.on_session(Event::Chats(vec![alex, group, sam]));

        // Empty input lists only existing 1:1 chats (group excluded).
        assert_eq!(
            app.new_chat_items(),
            vec![NewChatTarget::Existing(1), NewChatTarget::Existing(3)]
        );

        // Matching formatted phone number matches existing 1:1 chat without offering duplicate Direct entry.
        app.new_chat.input.replace("(555) 555-0101");
        assert_eq!(app.new_chat_items(), vec![NewChatTarget::Existing(1)]);

        // New phone number offers Start new chat entry.
        app.new_chat.input.replace("(555) 555-0199");
        assert_eq!(
            app.new_chat_items(),
            vec![NewChatTarget::Direct("(555) 555-0199".to_owned())]
        );

        // New email offers Start new chat entry.
        app.new_chat.input.replace("alex@example.com");
        assert_eq!(
            app.new_chat_items(),
            vec![NewChatTarget::Direct("alex@example.com".to_owned())]
        );

        // Existing email matches existing chat (case-insensitive) without duplicate Direct entry.
        app.new_chat.input.replace("SAM@EXAMPLE.COM");
        assert_eq!(app.new_chat_items(), vec![NewChatTarget::Existing(3)]);

        // Invalid non-matching handle offers nothing.
        app.new_chat.input.replace("abc");
        assert_eq!(app.new_chat_items(), vec![]);
    }

    #[test]
    fn transition_from_direct_to_real_conversation_preserves_compose_focus_and_syncs_chat_cursor() {
        use tapback_core::session::DirectConversationView;

        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::Chats(vec![
            chat(1, "Alex Example"),
            chat(2, "Book Club"),
        ]));
        app.chat_cursor = 1;

        app.on_session(Event::DirectConversation(Some(DirectConversationView {
            to: "+15555550199".to_owned(),
            messages: Vec::new(),
            can_send: true,
        })));
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(app.opened, None);

        // Follow-up draft typed while direct send transitions.
        app.direct_drafts
            .entry("+15555550199".to_owned())
            .or_default()
            .insert("follow-up");

        // Session emits Chats with new chat 99 at index 0, closes DirectConversation, opens Conversation(99).
        app.on_session(Event::Chats(vec![
            chat(99, "+15555550199"),
            chat(1, "Alex Example"),
            chat(2, "Book Club"),
        ]));
        app.on_session(Event::DirectConversation(None));
        app.on_session(Event::Conversation(Some(conversation(
            99,
            vec![mine(500, "Hello")],
        ))));

        assert_eq!(app.direct, None);
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(app.opened, Some(99));
        assert_eq!(app.chat_cursor, 0);
        assert_eq!(
            app.drafts.get(&99).map(crate::compose::Draft::text),
            Some("follow-up")
        );
    }

    #[test]
    fn new_chat_handle_matching_ignores_contact_name_digits_and_international_prefix() {
        use super::NewChatTarget;

        let mut app = app();
        let mut unit = chat(1, "Unit 404");
        unit.guid = "iMessage;-;+15555550101".to_owned();
        unit.search_terms = "+15555550101 Unit 404".to_owned();
        app.on_session(Event::Chats(vec![unit]));

        // Typing "404" matches "Unit 404" by title substring, but does NOT falsely count as an
        // exact handle match — so "Start new chat with 404" must still be offered.
        app.new_chat.input.replace("404");
        assert_eq!(
            app.new_chat_items(),
            vec![
                NewChatTarget::Existing(1),
                NewChatTarget::Direct("404".to_owned()),
            ]
        );

        // International "+5555550101" must NOT match US "+15555550101".
        app.new_chat.input.replace("+5555550101");
        assert_eq!(
            app.new_chat_items(),
            vec![NewChatTarget::Direct("+5555550101".to_owned())]
        );
    }

    #[test]
    fn open_chat_failed_clears_pending_direct_to() {
        let mut app = app();
        app.pending_direct_to = Some("+15555550199".to_owned());
        app.on_session(Event::OpenChatFailed { chat_id: 99 });
        assert_eq!(app.pending_direct_to, None);
    }
}
