//! The window's state: what the session last said, and where the user is in it.

use std::collections::HashMap;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use ratatui::layout::Rect;
use tapback_core::session::{
    AttachmentState, ChatView, ConversationView, Event, LinkState, MessageKey, Notice,
};

use crate::compose::Draft;

/// The pane that keys go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    List,
    Messages,
    Compose,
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
    /// The rows of each message on screen, as much of it as shows, with its index in the
    /// conversation.
    pub message_rows: Vec<(Rect, usize)>,
    /// The newest message's last row is on screen.
    pub newest_on_screen: bool,
    /// The oldest loaded message's first row is on screen.
    pub oldest_on_screen: bool,
}

/// How opening one attachment is going, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub message_id: i64,
    pub index: usize,
    /// The attachment's name, kept from its first event: the chat can close before it opens.
    pub name: String,
    pub state: AttachmentState,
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
    /// The newest message of the conversation the last frame laid out. The rows after it in the
    /// next frame came meanwhile.
    pub(crate) newest_drawn: Option<MessageKey>,
    /// Each chat's unsent text, by chat id.
    pub drafts: HashMap<i64, Draft>,
    pub areas: Areas,
    /// The next frame scrolls the selected message fully on screen, then clears this.
    pub(crate) reveal_cursor: bool,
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
    pub(crate) quit: bool,
}

impl App {
    #[must_use]
    pub fn new(read_only: bool, mouse: bool) -> App {
        App {
            focus: Focus::List,
            chat_cursor: 0,
            message_cursor: None,
            scroll_from_bottom: 0,
            newest_drawn: None,
            drafts: HashMap::new(),
            areas: Areas::default(),
            reveal_cursor: false,
            list_offset: 0,
            chats: Vec::new(),
            conversation: None,
            link: LinkState::Connecting,
            notices: Vec::new(),
            retry_at: None,
            activity: None,
            read_only,
            mouse,
            imsg_location: None,
            tz: TimeZone::system(),
            clock: Timestamp::now,
            opened: None,
            seen_newest: None,
            older_asked: None,
            quit: false,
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
            }
        }
        self.conversation = next;
    }

    fn attachment(&mut self, message_id: i64, index: usize, state: AttachmentState) {
        let name = match self.activity.take() {
            Some(activity) if activity.message_id == message_id && activity.index == index => {
                activity.name
            }
            _ => self
                .conversation
                .iter()
                .flat_map(|conversation| &conversation.messages)
                .find(|message| message.key == MessageKey::Row(message_id))
                .and_then(|message| message.attachments.get(index))
                .map_or_else(
                    || "attachment".to_owned(),
                    |attachment| attachment.name.clone(),
                ),
        };
        self.activity = Some(Activity {
            message_id,
            index,
            name,
            state,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tapback_core::session::{
        AttachmentKind, AttachmentState, AttachmentView, Event, LinkState, MessageKey, Notice,
        PreviewState,
    };

    use super::{App, Focus};
    use crate::test_support::{app, at, chat, conversation, message, mine, now};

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
        assert_eq!(shown(&app), Some(("a.jpg".to_owned(), started.clone())));
        app.on_session(attachment(10, 1, AttachmentState::Opened));
        assert_eq!(
            shown(&app),
            Some(("b.pdf".to_owned(), AttachmentState::Opened))
        );
        app.on_session(attachment(10, 0, started));
        // Closing the chat does not lose the name of an attachment still opening.
        app.on_session(Event::Conversation(None));
        app.on_session(attachment(10, 0, AttachmentState::Opened));
        assert_eq!(
            shown(&app),
            Some(("a.jpg".to_owned(), AttachmentState::Opened))
        );
        app.on_session(attachment(99, 0, AttachmentState::Opened));
        assert_eq!(
            shown(&app),
            Some(("attachment".to_owned(), AttachmentState::Opened))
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
}
