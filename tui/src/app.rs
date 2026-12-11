//! The window's state: what the session last said, and where the user is in it.

use std::collections::HashMap;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use ratatui::layout::Rect;
use tapback_core::config::MessageStyle;
use tapback_core::session::{
    AttachmentKind, AttachmentState, AttachmentView, ChatView, ConversationView, Event, LinkState,
    MessageKey, Notice, PreviewState,
};

use crate::compose::Draft;
use crate::images::{DecodeJob, DecodeOutcome, DecodeResult, ImageStore};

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

/// State of the `Ctrl-K` quick-switcher modal overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Switcher {
    pub query: String,
    /// Selected index within the filtered matches.
    pub cursor: usize,
    /// First match row shown when the list scrolls.
    pub offset: usize,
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
    /// The newest message's last row is on screen.
    pub newest_on_screen: bool,
    /// The oldest loaded message's first row is on screen.
    pub oldest_on_screen: bool,
    /// The quick-switcher popup's outer area when open, for click-outside dismissal.
    pub switcher: Option<Rect>,
    /// Each match row drawn inside the quick-switcher popup, with its chat's id.
    pub switcher_rows: Vec<(Rect, i64)>,
}

/// Status-line activity for opening an attachment or a failed inline preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityState {
    Attachment(AttachmentState),
    PreviewFailed(String),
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
    pub areas: Areas,
    /// The next frame scrolls the selected message fully on screen, then clears this.
    pub(crate) reveal_cursor: bool,
    /// The next loop iteration clears and redraws the full terminal (set by Ctrl-L).
    pub(crate) clear_screen: bool,
    /// The first chat on screen.
    pub(crate) list_offset: usize,
    /// Newest first.
    pub(crate) chats: Vec<ChatView>,
    pub(crate) conversation: Option<ConversationView>,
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
    /// The chat the window last asked the session to open, which is where the session sends.
    pub(crate) opened: Option<i64>,
    /// The newest message `Seen` was sent for, kept while it stays on screen.
    pub(crate) seen_newest: Option<MessageKey>,
    /// The oldest message `LoadOlder` was sent for, kept while it stays on screen.
    pub(crate) older_asked: Option<MessageKey>,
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
    /// Quick-switcher modal overlay (`Ctrl-K`), `None` when closed.
    pub(crate) switcher: Option<Switcher>,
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
            areas: Areas::default(),
            reveal_cursor: false,
            clear_screen: false,
            list_offset: 0,
            chats: Vec::new(),
            conversation: None,
            link: LinkState::Connecting,
            notices: Vec::new(),
            retry_at: None,
            activity: None,
            read_only,
            mouse,
            message_style: MessageStyle::Rail,
            imsg_location: None,
            tz: TimeZone::system(),
            clock: Timestamp::now,
            opened: None,
            seen_newest: None,
            older_asked: None,
            images,
            vim: false,
            vim_mode: VimMode::Insert,
            pending_key: None,
            vim_desired_col: None,
            insert_undo_saved: false,
            switcher: None,
            quit: false,
        }
    }

    /// Clears any in-flight two-key Vim sequence and vertical-motion preferred column.
    pub(crate) fn clear_vim_pending(&mut self) {
        self.pending_key = None;
        self.vim_desired_col = None;
    }

    /// Chats matching the quick-switcher query (case-insensitive substring of title), in
    /// `self.chats` order.
    #[must_use]
    pub(crate) fn switcher_matches(&self) -> Vec<(usize, &ChatView)> {
        let Some(switcher) = &self.switcher else {
            return Vec::new();
        };
        let needle = switcher.query.to_lowercase();
        self.chats
            .iter()
            .enumerate()
            .filter(|(_, chat)| needle.is_empty() || chat.title.to_lowercase().contains(&needle))
            .collect()
    }

    /// Re-clamps the quick-switcher cursor after the chat list changes.
    pub(crate) fn clamp_switcher_cursor(&mut self) {
        let count = self.switcher_matches().len();
        if let Some(switcher) = &mut self.switcher {
            switcher.cursor = switcher.cursor.min(count.saturating_sub(1));
        }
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

    pub fn take_decode_jobs(&mut self) -> Vec<DecodeJob> {
        self.images
            .as_mut()
            .map_or_else(Vec::new, ImageStore::take_jobs)
    }

    pub fn take_kitty_deletes(&mut self) -> Option<String> {
        self.images
            .as_mut()
            .and_then(ImageStore::take_delete_escape)
    }

    pub fn take_clear_screen(&mut self) -> bool {
        std::mem::take(&mut self.clear_screen)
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
            Event::Ended { .. } => self.quit = true,
        }
    }

    /// Keeps the cursor on the same chat as the list reorders: an index would land on whichever
    /// chat moved into its place.
    fn set_chats(&mut self, chats: Vec<ChatView>) {
        let selected = self.chats.get(self.chat_cursor).map(|chat| chat.id);
        self.chats = chats;
        let last = self.chats.len().saturating_sub(1);
        self.chat_cursor = selected
            .and_then(|id| self.chats.iter().position(|chat| chat.id == id))
            .unwrap_or(self.chat_cursor.min(last));
        self.clamp_switcher_cursor();
    }

    /// Keeps the cursor on the same message as older ones load above it. Another chat opens at
    /// its newest message with nothing selected.
    fn set_conversation(&mut self, next: Option<ConversationView>) {
        let previous = self.conversation.take();
        match (&previous, &next, self.message_cursor) {
            (Some(old), Some(new), cursor) if old.chat_id == new.chat_id => {
                self.message_cursor = cursor.and_then(|cursor| {
                    let key = old.messages.get(cursor).map(|message| message.key);
                    key.and_then(|key| new.messages.iter().position(|m| m.key == key))
                        .or_else(|| new.messages.len().checked_sub(1).map(|l| cursor.min(l)))
                });
            }
            _ => {
                self.message_cursor = None;
                self.scroll_from_bottom = 0;
                self.scroll_anchor = None;
                self.clear_vim_pending();
                self.insert_undo_saved = false;
            }
        }
        self.conversation = next;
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
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use tapback_core::session::{
        AttachmentKind, AttachmentState, AttachmentView, Event, LinkState, MessageKey, Notice,
        PreviewState,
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
        assert_eq!(plain.take_decode_jobs(), []);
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
        assert_eq!(app.take_decode_jobs().len(), 1);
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
}
