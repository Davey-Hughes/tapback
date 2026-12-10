//! Synthetic chats and messages, and a terminal to draw them in, for the window's tests.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use tapback_core::session::{
    AttachmentKind, AttachmentView, Body, ChatView, ConversationView, MessageKey, MessageView,
    PreviewState,
};

use crate::app::App;
use crate::ui::render;

/// The tests' present: a Wednesday afternoon.
pub fn now() -> Timestamp {
    at("2026-12-09T15:00:00Z")
}

pub fn at(time: &str) -> Timestamp {
    time.parse().expect("a test timestamp")
}

/// A window that reads the time at `now()` in UTC, so that no test depends on the machine's zone
/// or date.
pub fn app() -> App {
    let mut app = App::new(false, true);
    app.tz = TimeZone::UTC;
    app.clock = now;
    app
}

/// A one-to-one chat with nothing unread, whose last message came at `now()`.
pub fn chat(id: i64, title: &str) -> ChatView {
    ChatView {
        id,
        guid: format!("chat-{id}"),
        title: title.to_owned(),
        last_message_at: Some(now()),
        unread: false,
        is_group: false,
    }
}

/// A message from someone else, an hour before `now()`.
pub fn message(id: i64, text: &str) -> MessageView {
    MessageView {
        key: MessageKey::Row(id),
        from_me: false,
        sender: Some("Avery Example".to_owned()),
        body: Body::Text(text.to_owned()),
        at: at("2026-12-09T14:00:00Z"),
        edited: false,
        reply: None,
        reactions: Vec::new(),
        attachments: Vec::new(),
        send_state: None,
    }
}

/// A message from the user, an hour before `now()`.
pub fn mine(id: i64, text: &str) -> MessageView {
    MessageView {
        from_me: true,
        sender: None,
        ..message(id, text)
    }
}

/// A photo of 1 KB.
pub fn photo(name: &str) -> AttachmentView {
    AttachmentView {
        kind: AttachmentKind::Photo,
        name: name.to_owned(),
        bytes: Some(1_000),
        preview: PreviewState::None,
    }
}

/// An open one-to-one chat that can send.
pub fn conversation(chat_id: i64, messages: Vec<MessageView>) -> ConversationView {
    ConversationView {
        chat_id,
        title: "Avery Example".to_owned(),
        is_group: false,
        messages,
        has_older: false,
        loading_older: false,
        can_send: true,
    }
}

/// Draws `app` once into a terminal of that size.
pub fn draw(app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("a test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("a draw into a test buffer");
    terminal
}

/// What was drawn in `area`, a string per row. A wide character's second cell reads as a space.
pub fn text_in(terminal: &Terminal<TestBackend>, area: Rect) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    (area.top()..area.bottom())
        .map(|y| {
            (area.left()..area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

/// The whole screen, a string per row.
pub fn screen(terminal: &Terminal<TestBackend>) -> Vec<String> {
    text_in(terminal, *terminal.backend().buffer().area())
}
