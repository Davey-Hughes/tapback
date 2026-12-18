//! Synthetic chats and messages, and a terminal to draw them in, for the window's tests.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Rect, Size};
use tapback_core::session::{
    AttachmentKind, AttachmentView, Body, ChatView, ConversationView, MessageKey, MessageView,
    PreviewState, SearchHitView,
};

use crate::app::App;
use crate::images::{
    DecodeJob, DecodeResult, ImageBackend, ImageStore, PreparedImage, kitty_delete_sequence,
    next_kitty_id, visible_image_rect,
};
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

/// A window like `app()`, with an `ImageStore` backed by a fresh `FakeImageBackend`.
pub fn app_with_images() -> (App, Arc<FakeImageBackend>) {
    let backend = Arc::new(FakeImageBackend::new());
    let mut app = App::with_images(false, true, Some(ImageStore::new(backend.clone())));
    app.tz = TimeZone::UTC;
    app.clock = now;
    (app, backend)
}

/// Runs every pending decode job on `app` against `backend` and delivers the result.
pub fn finish_decodes(app: &mut App, backend: &FakeImageBackend) {
    let jobs = app.visible_decode_jobs();
    finish_jobs(app, backend, jobs);
}

/// Runs `jobs` against `backend` and delivers each result to `app`.
pub fn finish_jobs(app: &mut App, backend: &FakeImageBackend, jobs: Vec<DecodeJob>) {
    for job in jobs {
        let result = backend.prepare(&job.path, job.target);
        app.on_image_decoded(DecodeResult {
            generation: job.generation,
            key: job.key,
            result,
        });
    }
}

/// A one-to-one chat with nothing unread, whose last message came at `now()`.
pub fn chat(id: i64, title: &str) -> ChatView {
    ChatView {
        id,
        guid: format!("chat-{id}"),
        title: title.to_owned(),
        last_message_at: Some(now()),
        last_message_preview: None,
        unread: false,
        is_group: false,
        known_contact: true,
        search_terms: title.to_owned(),
    }
}

/// A one-to-one chat from an unknown handle.
pub fn unknown_chat(id: i64, handle: &str) -> ChatView {
    ChatView {
        known_contact: false,
        ..chat(id, handle)
    }
}

/// A full-history search hit at `now()`.
pub fn search_hit(chat_id: i64, chat_title: &str, message_id: i64, text: &str) -> SearchHitView {
    SearchHitView {
        chat_id,
        chat_title: chat_title.to_owned(),
        message_id,
        sender: Some(chat_title.to_owned()),
        from_me: false,
        text: text.to_owned(),
        at: now(),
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
        delivery: None,
        thread_id: None,
        thread_reply_count: 0,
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
        has_newer: false,
        loading_newer: false,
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

/// A fake decoded image that paints `▓` into visible buffer cells and tracks whether it was
/// drawn into a non-empty intersection (simulating Kitty transmission).
#[derive(Debug)]
pub struct FakePreparedImage {
    size: Size,
    kitty_id: Option<u32>,
    transmitted: bool,
}

impl FakePreparedImage {
    #[must_use]
    pub fn new(size: Size, kitty_id: Option<u32>) -> Self {
        Self {
            size,
            kitty_id,
            transmitted: false,
        }
    }
}

impl PreparedImage for FakePreparedImage {
    fn size(&self) -> Size {
        self.size
    }

    fn render(&mut self, area: Rect, pos: (i16, i16), buf: &mut Buffer) {
        let Some(visible) = visible_image_rect(area, pos, self.size, *buf.area()) else {
            return;
        };
        for y in visible.top()..visible.bottom() {
            for x in visible.left()..visible.right() {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol("▓");
                }
            }
        }
        self.transmitted = true;
    }

    fn kitty_id(&self) -> Option<u32> {
        self.transmitted.then_some(self.kitty_id).flatten()
    }
}

type DimResults = HashMap<PathBuf, Result<(u32, u32), String>>;

/// Deterministic `ImageBackend` stand-in for tests that never construct a `Picker`.
#[derive(Debug)]
pub struct FakeImageBackend {
    font: (u16, u16),
    is_tmux: bool,
    default_dims: (u32, u32),
    next_id: AtomicU32,
    dim_results: Mutex<DimResults>,
    prepare_errors: Mutex<HashMap<PathBuf, String>>,
    prepare_calls: Mutex<Vec<(PathBuf, Size)>>,
}

impl Default for FakeImageBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeImageBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            font: (10, 20),
            is_tmux: false,
            default_dims: (200, 120),
            next_id: AtomicU32::new(1),
            dim_results: Mutex::new(HashMap::new()),
            prepare_errors: Mutex::new(HashMap::new()),
            prepare_calls: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn with_font(mut self, font: (u16, u16)) -> Self {
        self.font = font;
        self
    }

    #[must_use]
    pub fn with_dims(mut self, dims: (u32, u32)) -> Self {
        self.default_dims = dims;
        self
    }

    #[must_use]
    pub fn with_tmux(mut self, is_tmux: bool) -> Self {
        self.is_tmux = is_tmux;
        self
    }

    pub fn set_dimensions(&self, path: impl Into<PathBuf>, result: Result<(u32, u32), &str>) {
        self.dim_results
            .lock()
            .expect("fake dimensions lock")
            .insert(path.into(), result.map_err(str::to_owned));
    }

    pub fn set_prepare_error(&self, path: impl Into<PathBuf>, reason: &str) {
        self.prepare_errors
            .lock()
            .expect("fake prepare errors lock")
            .insert(path.into(), reason.to_owned());
    }

    #[must_use]
    pub fn prepare_calls(&self) -> Vec<(PathBuf, Size)> {
        self.prepare_calls
            .lock()
            .expect("fake prepare calls lock")
            .clone()
    }
}

impl ImageBackend for FakeImageBackend {
    fn font_size(&self) -> (u16, u16) {
        self.font
    }

    fn dimensions(&self, path: &Path) -> io::Result<(u32, u32)> {
        match self
            .dim_results
            .lock()
            .expect("fake dimensions lock")
            .get(path)
        {
            Some(Ok(dims)) => Ok(*dims),
            Some(Err(reason)) => Err(io::Error::other(reason.clone())),
            None => Ok(self.default_dims),
        }
    }

    fn prepare(&self, path: &Path, target: Size) -> io::Result<Box<dyn PreparedImage>> {
        self.prepare_calls
            .lock()
            .expect("fake prepare calls lock")
            .push((path.to_path_buf(), target));
        if let Some(reason) = self
            .prepare_errors
            .lock()
            .expect("fake prepare errors lock")
            .get(path)
        {
            return Err(io::Error::other(reason.clone()));
        }
        let id = next_kitty_id(&self.next_id);
        Ok(Box::new(FakePreparedImage::new(target, Some(id))))
    }

    fn delete_escape(&self, ids: &[u32]) -> Option<String> {
        kitty_delete_sequence(ids, self.is_tmux)
    }
}
