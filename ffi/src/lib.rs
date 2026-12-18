//! `UniFFI` bridge exposing `tapback-core` sessions, exhaustive view mirrors, and local
//! attachment/handle helpers for desktop front ends.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions as FsOpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use tapback_core::attach::AttachError;
use tapback_core::config::{self, Overrides, Platform};
use tapback_core::dirs;
use tapback_core::log::ProtocolLog;
use tapback_core::session::{self as core, SessionOptions};
use tapback_core::stage::{MAX_UPLOAD_BYTES, validate_local_file};

uniffi::setup_scaffolding!();

/// Config file name inside the tapback config directory.
const CONFIG_FILE: &str = "config.toml";
/// Subdirectory under the cache directory for pasted clipboard images, matching TUI pruning.
const CLIPBOARD_DIR: &str = "clipboard";

static CLIPBOARD_SEQ: AtomicU64 = AtomicU64::new(0);

/// Options passed to [`Session::open`].
#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Record)]
pub struct OpenOptions {
    pub host: Option<String>,
    pub local: bool,
    pub read_only: bool,
    pub log_path: Option<String>,
}

/// Validated local file metadata returned by [`inspect_attachment`] and [`save_clipboard_image`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StagedAttachmentInfo {
    pub path: String,
    pub name: String,
    pub bytes: u64,
    pub kind: AttachmentKind,
}

/// Error returned across FFI by attachment and clipboard helpers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("{detail}")]
    Message { detail: String },
}

/// A running `tapback-core` session, or a startup error waiting to emit one fatal `Event::Ended`.
#[derive(uniffi::Object)]
pub struct Session(SessionInner);

// Boxing `tapback_core::session::Session` would add indirection for a single long-lived object.
#[allow(clippy::large_enum_variant)]
enum SessionInner {
    Core(core::Session),
    // Startup failures never throw across FFI; `next_event()` drains this once into `Event::Ended`.
    Failed(Mutex<Option<String>>),
}

#[uniffi::export]
impl Session {
    /// Starts a session from user configuration and `options`, returning immediately.
    ///
    /// Startup errors (config, directory, mode, or log failures) never throw across FFI; instead
    /// the returned session emits `Event::Ended { fatal: Some(message) }` once from
    /// [`Self::next_event`], followed by `None`.
    #[uniffi::constructor]
    #[allow(clippy::needless_pass_by_value)]
    #[must_use]
    pub fn open(options: OpenOptions) -> Arc<Self> {
        let path_var = std::env::var_os("PATH");
        let find = |program: &str| find_program(path_var.as_deref(), program);
        let dirs = (|| -> Result<_, String> {
            let config_dir =
                dirs::config_dir().map_err(|e| format!("cannot find the config directory: {e}"))?;
            let state_dir =
                dirs::state_dir().map_err(|e| format!("cannot find the state directory: {e}"))?;
            let cache_dir =
                dirs::cache_dir().map_err(|e| format!("cannot find the cache directory: {e}"))?;
            Ok((config_dir, state_dir, cache_dir))
        })();
        match dirs {
            Ok((config_dir, state_dir, cache_dir)) => Self::open_with(
                &options,
                &config_dir,
                &state_dir,
                &cache_dir,
                Platform::current(),
                &find,
            ),
            Err(msg) => Self::failed(msg),
        }
    }

    /// Queues `action` on the session; a safe no-op if the session failed at startup or closed.
    #[allow(clippy::needless_pass_by_value)]
    pub fn send(&self, action: Action) {
        if let SessionInner::Core(session) = &self.0 {
            session.send(action.into());
        }
    }

    /// Blocks until the next event arrives, returning `None` once the session has ended.
    pub fn next_event(&self) -> Option<Event> {
        match &self.0 {
            SessionInner::Core(session) => session.next_event().map(Event::from),
            SessionInner::Failed(fatal) => fatal
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .map(|msg| Event::Ended { fatal: Some(msg) }),
        }
    }

    /// Ends the session and waits for its worker thread to exit; a safe no-op when already closed
    /// or failed at startup.
    pub fn close(&self) {
        if let SessionInner::Core(session) = &self.0 {
            session.close();
        }
    }
}

impl Session {
    fn failed(message: String) -> Arc<Self> {
        Arc::new(Self(SessionInner::Failed(Mutex::new(Some(message)))))
    }

    fn open_with(
        options: &OpenOptions,
        config_dir: &Path,
        state_dir: &Path,
        cache_dir: &Path,
        platform: Platform,
        find: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> Arc<Self> {
        match build_session_options(options, config_dir, state_dir, cache_dir, platform, find) {
            Ok(session_options) => Arc::new(Self(SessionInner::Core(core::Session::open(
                session_options,
            )))),
            Err(msg) => Self::failed(msg),
        }
    }

    #[cfg(test)]
    fn from_core(session: core::Session) -> Arc<Self> {
        Arc::new(Self(SessionInner::Core(session)))
    }
}

/// Resolves config, mode, log file, and `SessionOptions` for the GUI.
///
/// Inline photo previews are always enabled (`inline_photos = true`) regardless of
/// `[photos].inline`, which only gates terminal protocol probing in the TUI, while still
/// honoring `[photos].prefetch_max_mb`.
fn build_session_options(
    options: &OpenOptions,
    config_dir: &Path,
    state_dir: &Path,
    cache_dir: &Path,
    platform: Platform,
    find: &dyn Fn(&str) -> Option<PathBuf>,
) -> Result<SessionOptions, String> {
    if options.host.is_some() && options.local {
        return Err("--host and --local cannot be used together".to_owned());
    }
    let config_path = config_dir.join(CONFIG_FILE);
    let config = config::load(&config_path).map_err(|e| e.to_string())?;
    let overrides = Overrides {
        host: options.host.clone(),
        local: options.local,
    };
    let mode = config::resolve_mode(&config, &config_path, &overrides, platform, find)
        .map_err(|e| e.to_string())?;
    let log = options
        .log_path
        .as_deref()
        .map(|path| {
            let path = Path::new(path);
            ProtocolLog::open(path)
                .map_err(|e| format!("cannot open the log file {}: {e}", path.display()))
        })
        .transpose()?;
    // Inline previews are always on in the GUI; `[photos].inline` only controls TUI terminal probing.
    let mut session_options =
        SessionOptions::for_mode(&mode, &config, platform, options.read_only, log, true)
            .map_err(|e| format!("cannot find the state and cache directories: {e}"))?;
    session_options.state_dir = state_dir.to_path_buf();
    session_options.cache_dir = cache_dir.to_path_buf();
    Ok(session_options)
}

fn find_program(path_var: Option<&OsStr>, program: &str) -> Option<PathBuf> {
    find_program_with(path_var, program, cfg!(windows))
}

fn find_program_with(path_var: Option<&OsStr>, program: &str, is_windows: bool) -> Option<PathBuf> {
    let program = Path::new(program);
    if program.is_absolute() {
        return program_candidates(program, is_windows)
            .into_iter()
            .find(|candidate| runnable(candidate));
    }
    let names = program_candidates(program, is_windows);
    std::env::split_paths(path_var?)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| runnable(candidate))
}

fn program_candidates(program: &Path, is_windows: bool) -> Vec<PathBuf> {
    let mut candidates = vec![program.to_path_buf()];
    if is_windows && program.extension().is_none() && program.file_name().is_some() {
        candidates.push(program.with_extension("exe"));
    }
    candidates
}

fn runnable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file()
}

/// Validates `path` against `tapback-core`'s upload constraints and classifies it as a photo or
/// generic file.
///
/// # Errors
/// Returns [`FfiError::Message`] when `path` is missing, unreadable, a directory, empty, non-UTF-8,
/// or exceeds [`MAX_UPLOAD_BYTES`].
#[uniffi::export]
#[allow(clippy::needless_pass_by_value)]
pub fn inspect_attachment(path: String) -> Result<StagedAttachmentInfo, FfiError> {
    inspect_attachment_path(Path::new(&path))
}

fn inspect_attachment_path(path: &Path) -> Result<StagedAttachmentInfo, FfiError> {
    let (canonical, bytes) = validate_local_file(path).map_err(|err| FfiError::Message {
        detail: match err.kind() {
            io::ErrorKind::NotFound => "file not found".to_owned(),
            io::ErrorKind::PermissionDenied => "file is not readable".to_owned(),
            _ => err.to_string(),
        },
    })?;
    let path_str = canonical
        .to_str()
        .ok_or_else(|| FfiError::Message {
            detail: "file path is not UTF-8".to_owned(),
        })?
        .to_owned();
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "attachment".to_owned());
    let kind = classify_kind(&canonical);
    Ok(StagedAttachmentInfo {
        path: path_str,
        name,
        bytes,
        kind,
    })
}

fn classify_kind(path: &Path) -> AttachmentKind {
    let is_photo = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "tiff" | "tif"
            )
        });
    if is_photo {
        AttachmentKind::Photo
    } else {
        AttachmentKind::File
    }
}

/// Writes clipboard image bytes atomically (`0600` on Unix) under
/// `<cache_dir>/clipboard/clipboard-<unix_secs>-<seq>.<ext>` so cache pruning manages them
/// alongside TUI clipboard captures.
///
/// # Errors
/// Returns [`FfiError::Message`] when `bytes` is empty, exceeds [`MAX_UPLOAD_BYTES`], `ext` is not
/// `png`, `jpg`, or `jpeg`, or the cache file cannot be written.
#[uniffi::export]
#[allow(clippy::needless_pass_by_value)]
pub fn save_clipboard_image(bytes: Vec<u8>, ext: String) -> Result<StagedAttachmentInfo, FfiError> {
    let valid_ext = validate_clipboard_input(&bytes, &ext)?;
    let cache_dir = dirs::cache_dir().map_err(|e| FfiError::Message {
        detail: format!("cannot find the cache directory: {e}"),
    })?;
    write_clipboard_image(&cache_dir, &bytes, valid_ext)
}

#[cfg(test)]
fn save_clipboard_image_in(
    cache_dir: &Path,
    bytes: &[u8],
    ext: &str,
) -> Result<StagedAttachmentInfo, FfiError> {
    let valid_ext = validate_clipboard_input(bytes, ext)?;
    write_clipboard_image(cache_dir, bytes, valid_ext)
}

fn validate_clipboard_input(bytes: &[u8], ext: &str) -> Result<&'static str, FfiError> {
    if bytes.is_empty() {
        return Err(FfiError::Message {
            detail: "clipboard image is empty".to_owned(),
        });
    }
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if len > MAX_UPLOAD_BYTES {
        return Err(FfiError::Message {
            detail: "clipboard image exceeds 100 MiB upload limit".to_owned(),
        });
    }
    match ext.trim().to_ascii_lowercase().as_str() {
        "png" => Ok("png"),
        "jpg" => Ok("jpg"),
        "jpeg" => Ok("jpeg"),
        _ => Err(FfiError::Message {
            detail: "clipboard image must be png, jpg, or jpeg".to_owned(),
        }),
    }
}

fn write_clipboard_image(
    cache_dir: &Path,
    bytes: &[u8],
    ext: &str,
) -> Result<StagedAttachmentInfo, FfiError> {
    let dir = cache_dir.join(CLIPBOARD_DIR);
    create_private_dir(&dir).map_err(|e| FfiError::Message {
        detail: format!("cannot create clipboard cache directory: {e}"),
    })?;

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let seq = CLIPBOARD_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("clipboard-{secs}-{seq}.{ext}");
    let dest = dir.join(&name);
    let part = dir.join(format!(".{name}.{}.part", process::id()));

    let written = (|| -> io::Result<()> {
        let mut opts = FsOpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&part)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        // Windows cannot rename over or move a file while an open handle exists.
        drop(file);
        fs::rename(&part, &dest)?;
        Ok(())
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(&part);
        return Err(FfiError::Message {
            detail: format!("cannot save clipboard image: {err}"),
        });
    }

    inspect_attachment_path(&dest)
}

fn create_private_dir(folder: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(folder)
}

/// Whether two 1:1 handles refer to the same recipient (delegating to
/// [`tapback_core::session::handles_match`]).
#[uniffi::export]
#[allow(clippy::needless_pass_by_value)]
#[must_use]
pub fn handles_match(a: String, b: String) -> bool {
    core::handles_match(&a, &b)
}

/// Trims `raw` and returns `Some(trimmed)` when it is a syntactically valid 1:1 direct-chat
/// handle (matching the TUI New Chat picker rules), else `None`.
#[uniffi::export]
#[allow(clippy::needless_pass_by_value)]
#[must_use]
pub fn validate_direct_handle(raw: String) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((local, domain)) = s.split_once('@') {
        let valid_email = !local.is_empty()
            && !domain.is_empty()
            && !domain.contains('@')
            && !s.chars().any(char::is_whitespace);
        return valid_email.then(|| s.to_owned());
    }
    let mut digits = 0usize;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if !matches!(ch, '+' | '-' | '(' | ')' | '.' | ' ') {
            return None;
        }
    }
    (digits >= 3).then(|| s.to_owned())
}

// --- Exhaustive mirror types ---

/// FFI mirror of [`tapback_core::session::Action`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum Action {
    OpenChat {
        chat_id: i64,
    },
    OpenChatAt {
        chat_id: i64,
        message_id: i64,
        at: i64,
    },
    CloseChat,
    StartDirect {
        to: String,
    },
    CloseDirect,
    LoadOlder,
    LoadNewer,
    JumpToLatest,
    Seen {
        chat_id: i64,
    },
    SendText {
        text: String,
    },
    SendAttachment {
        path: String,
        text: Option<String>,
    },
    OpenAttachment {
        message_id: i64,
        index: u64,
    },
    LoadPreview {
        message_id: i64,
        index: u64,
    },
    Reconnect,
    SearchMessages {
        query: String,
        chat_id: Option<i64>,
    },
    ClearSearch,
    PrefetchChats {
        chat_ids: Vec<i64>,
    },
}

/// FFI mirror of [`tapback_core::session::Event`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
// UniFFI enums cannot box variant payloads; events are moved through a single channel.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    Link(LinkState),
    Chats(Vec<ChatView>),
    Conversation(Option<ConversationView>),
    DirectConversation(Option<DirectConversationView>),
    Attachment {
        message_id: i64,
        index: u64,
        state: AttachmentState,
    },
    Notice(Notice),
    ContactsLoading(bool),
    SearchResults {
        query: String,
        results: Vec<SearchHitView>,
        unsupported: bool,
        error: Option<String>,
    },
    OpenChatFailed {
        chat_id: i64,
    },
    Ended {
        fatal: Option<String>,
    },
}

/// FFI mirror of [`tapback_core::session::LinkState`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum LinkState {
    Connecting,
    Connected,
    Reconnecting { attempt: u32, retry_in: u64 },
    Failed { reason: FailReason },
}

/// FFI mirror of [`tapback_core::session::FailReason`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FailReason {
    MissingMethod(String),
    Incompatible { method: String },
    ImsgNotFound,
    SshNotFound,
    SshRefused { detail: Vec<String> },
}

/// FFI mirror of [`tapback_core::session::Notice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Notice {
    DatabaseUnavailable,
    SendBlocked,
    ContactsUnavailable,
    UploadFailed,
}

/// FFI mirror of [`tapback_core::session::ChatView`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChatView {
    pub id: i64,
    pub guid: String,
    pub title: String,
    pub last_message_at: Option<i64>,
    pub last_message_preview: Option<String>,
    pub unread: bool,
    pub is_group: bool,
    pub known_contact: bool,
    pub search_terms: String,
}

/// FFI mirror of [`tapback_core::session::SearchHitView`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SearchHitView {
    pub chat_id: i64,
    pub chat_title: String,
    pub message_id: i64,
    pub sender: Option<String>,
    pub from_me: bool,
    pub text: String,
    pub at: i64,
}

/// FFI mirror of [`tapback_core::session::ConversationView`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
// Each flag represents an independent UI capability or pagination state from `tapback-core`.
#[allow(clippy::struct_excessive_bools)]
pub struct ConversationView {
    pub chat_id: i64,
    pub title: String,
    pub is_group: bool,
    pub messages: Vec<MessageView>,
    pub has_older: bool,
    pub loading_older: bool,
    pub has_newer: bool,
    pub loading_newer: bool,
    pub can_send: bool,
}

/// FFI mirror of [`tapback_core::session::DirectConversationView`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DirectConversationView {
    pub to: String,
    pub messages: Vec<MessageView>,
    pub can_send: bool,
}

/// FFI mirror of [`tapback_core::session::MessageKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum MessageKey {
    Row(i64),
    Local(u64),
}

/// FFI mirror of [`tapback_core::session::MessageView`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MessageView {
    pub key: MessageKey,
    pub from_me: bool,
    pub sender: Option<String>,
    pub body: Body,
    pub at: i64,
    pub edited: bool,
    pub reply: Option<ReplyView>,
    pub reactions: Vec<ReactionCount>,
    pub attachments: Vec<AttachmentView>,
    pub send_state: Option<SendState>,
    pub delivery: Option<DeliveryStatus>,
    pub thread_id: Option<String>,
    pub thread_reply_count: u32,
}

/// FFI mirror of [`tapback_core::session::Body`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum Body {
    Text(String),
    Unsent,
    Unsupported,
}

/// FFI mirror of [`tapback_core::session::ReplyView`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ReplyView {
    Quote(String),
    Unknown,
}

/// FFI mirror of [`tapback_core::session::ReactionCount`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ReactionCount {
    pub kind: String,
    pub count: u64,
    pub mine: bool,
}

/// FFI mirror of [`tapback_core::session::AttachmentView`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AttachmentView {
    pub kind: AttachmentKind,
    pub name: String,
    pub bytes: Option<u64>,
    pub preview: PreviewState,
}

/// FFI mirror of [`tapback_core::session::AttachmentKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AttachmentKind {
    Photo,
    File,
    Missing,
}

/// FFI mirror of [`tapback_core::session::PreviewState`].
#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Enum)]
pub enum PreviewState {
    #[default]
    None,
    Loading,
    Ready(String),
    Failed(String),
}

/// FFI mirror of [`tapback_core::session::SendState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SendState {
    Uploading,
    Sending,
    Sent,
    NotSent,
    MaybeSent,
}

/// FFI mirror of [`tapback_core::session::DeliveryStatus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DeliveryStatus {
    Delivered { at: Option<i64> },
    Read { at: Option<i64> },
    SentAsSms,
    Failed,
}

/// FFI mirror of [`tapback_core::session::AttachmentState`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AttachmentState {
    Fetching { done: u64, total: Option<u64> },
    Opened,
    Failed(String),
}

// --- Conversions ---
// Every `From` implementation destructures all fields and variants explicitly so additions or
// renames in `tapback-core` break compilation here rather than dropping fields silently.

fn usize_to_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn u64_to_usize(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

fn timestamp_from_ms(ms: i64) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap_or(if ms < 0 {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    })
}

fn format_attach_error(err: &AttachError) -> String {
    match err {
        AttachError::Missing
        | AttachError::OutsideMessages
        | AttachError::Fetch(_)
        | AttachError::Open(_) => err.to_string(),
    }
}

impl From<core::Action> for Action {
    fn from(action: core::Action) -> Self {
        match action {
            core::Action::OpenChat { chat_id } => Self::OpenChat { chat_id },
            core::Action::OpenChatAt {
                chat_id,
                message_id,
                at,
            } => Self::OpenChatAt {
                chat_id,
                message_id,
                at: at.as_millisecond(),
            },
            core::Action::CloseChat => Self::CloseChat,
            core::Action::StartDirect { to } => Self::StartDirect { to },
            core::Action::CloseDirect => Self::CloseDirect,
            core::Action::LoadOlder => Self::LoadOlder,
            core::Action::LoadNewer => Self::LoadNewer,
            core::Action::JumpToLatest => Self::JumpToLatest,
            core::Action::Seen { chat_id } => Self::Seen { chat_id },
            core::Action::SendText { text } => Self::SendText { text },
            core::Action::SendAttachment { path, text } => Self::SendAttachment {
                path: path.to_string_lossy().into_owned(),
                text,
            },
            core::Action::OpenAttachment { message_id, index } => Self::OpenAttachment {
                message_id,
                index: usize_to_u64(index),
            },
            core::Action::LoadPreview { message_id, index } => Self::LoadPreview {
                message_id,
                index: usize_to_u64(index),
            },
            core::Action::Reconnect => Self::Reconnect,
            core::Action::SearchMessages { query, chat_id } => {
                Self::SearchMessages { query, chat_id }
            }
            core::Action::ClearSearch => Self::ClearSearch,
            core::Action::PrefetchChats { chat_ids } => Self::PrefetchChats { chat_ids },
        }
    }
}

impl From<Action> for core::Action {
    fn from(action: Action) -> Self {
        match action {
            Action::OpenChat { chat_id } => Self::OpenChat { chat_id },
            Action::OpenChatAt {
                chat_id,
                message_id,
                at,
            } => Self::OpenChatAt {
                chat_id,
                message_id,
                at: timestamp_from_ms(at),
            },
            Action::CloseChat => Self::CloseChat,
            Action::StartDirect { to } => Self::StartDirect { to },
            Action::CloseDirect => Self::CloseDirect,
            Action::LoadOlder => Self::LoadOlder,
            Action::LoadNewer => Self::LoadNewer,
            Action::JumpToLatest => Self::JumpToLatest,
            Action::Seen { chat_id } => Self::Seen { chat_id },
            Action::SendText { text } => Self::SendText { text },
            Action::SendAttachment { path, text } => Self::SendAttachment {
                path: PathBuf::from(path),
                text,
            },
            Action::OpenAttachment { message_id, index } => Self::OpenAttachment {
                message_id,
                index: u64_to_usize(index),
            },
            Action::LoadPreview { message_id, index } => Self::LoadPreview {
                message_id,
                index: u64_to_usize(index),
            },
            Action::Reconnect => Self::Reconnect,
            Action::SearchMessages { query, chat_id } => Self::SearchMessages { query, chat_id },
            Action::ClearSearch => Self::ClearSearch,
            Action::PrefetchChats { chat_ids } => Self::PrefetchChats { chat_ids },
        }
    }
}

impl From<core::Event> for Event {
    fn from(event: core::Event) -> Self {
        match event {
            core::Event::Link(link) => Self::Link(link.into()),
            core::Event::Chats(chats) => Self::Chats(chats.into_iter().map(Into::into).collect()),
            core::Event::Conversation(conv) => Self::Conversation(conv.map(Into::into)),
            core::Event::DirectConversation(conv) => Self::DirectConversation(conv.map(Into::into)),
            core::Event::Attachment {
                message_id,
                index,
                state,
            } => Self::Attachment {
                message_id,
                index: usize_to_u64(index),
                state: state.into(),
            },
            core::Event::Notice(notice) => Self::Notice(notice.into()),
            core::Event::ContactsLoading(loading) => Self::ContactsLoading(loading),
            core::Event::SearchResults {
                query,
                results,
                unsupported,
                error,
            } => Self::SearchResults {
                query,
                results: results.into_iter().map(Into::into).collect(),
                unsupported,
                error,
            },
            core::Event::OpenChatFailed { chat_id } => Self::OpenChatFailed { chat_id },
            core::Event::Ended { fatal } => Self::Ended { fatal },
        }
    }
}

impl From<core::LinkState> for LinkState {
    fn from(link: core::LinkState) -> Self {
        match link {
            core::LinkState::Connecting => Self::Connecting,
            core::LinkState::Connected => Self::Connected,
            core::LinkState::Reconnecting { attempt, retry_in } => Self::Reconnecting {
                attempt,
                retry_in: u64::try_from(retry_in.as_millis()).unwrap_or(u64::MAX),
            },
            core::LinkState::Failed { reason } => Self::Failed {
                reason: reason.into(),
            },
        }
    }
}

impl From<core::FailReason> for FailReason {
    fn from(reason: core::FailReason) -> Self {
        match reason {
            core::FailReason::MissingMethod(method) => Self::MissingMethod(method),
            core::FailReason::Incompatible { method } => Self::Incompatible { method },
            core::FailReason::ImsgNotFound => Self::ImsgNotFound,
            core::FailReason::SshNotFound => Self::SshNotFound,
            core::FailReason::SshRefused { detail } => Self::SshRefused { detail },
        }
    }
}

impl From<core::Notice> for Notice {
    fn from(notice: core::Notice) -> Self {
        match notice {
            core::Notice::DatabaseUnavailable => Self::DatabaseUnavailable,
            core::Notice::SendBlocked => Self::SendBlocked,
            core::Notice::ContactsUnavailable => Self::ContactsUnavailable,
            core::Notice::UploadFailed => Self::UploadFailed,
        }
    }
}

impl From<core::ChatView> for ChatView {
    fn from(chat: core::ChatView) -> Self {
        let core::ChatView {
            id,
            guid,
            title,
            last_message_at,
            last_message_preview,
            unread,
            is_group,
            known_contact,
            search_terms,
        } = chat;
        Self {
            id,
            guid,
            title,
            last_message_at: last_message_at.map(Timestamp::as_millisecond),
            last_message_preview,
            unread,
            is_group,
            known_contact,
            search_terms,
        }
    }
}

impl From<core::SearchHitView> for SearchHitView {
    fn from(hit: core::SearchHitView) -> Self {
        let core::SearchHitView {
            chat_id,
            chat_title,
            message_id,
            sender,
            from_me,
            text,
            at,
        } = hit;
        Self {
            chat_id,
            chat_title,
            message_id,
            sender,
            from_me,
            text,
            at: at.as_millisecond(),
        }
    }
}

impl From<core::ConversationView> for ConversationView {
    fn from(conv: core::ConversationView) -> Self {
        let core::ConversationView {
            chat_id,
            title,
            is_group,
            messages,
            has_older,
            loading_older,
            has_newer,
            loading_newer,
            can_send,
        } = conv;
        Self {
            chat_id,
            title,
            is_group,
            messages: messages.into_iter().map(Into::into).collect(),
            has_older,
            loading_older,
            has_newer,
            loading_newer,
            can_send,
        }
    }
}

impl From<core::DirectConversationView> for DirectConversationView {
    fn from(conv: core::DirectConversationView) -> Self {
        let core::DirectConversationView {
            to,
            messages,
            can_send,
        } = conv;
        Self {
            to,
            messages: messages.into_iter().map(Into::into).collect(),
            can_send,
        }
    }
}

impl From<core::MessageKey> for MessageKey {
    fn from(key: core::MessageKey) -> Self {
        match key {
            core::MessageKey::Row(id) => Self::Row(id),
            core::MessageKey::Local(id) => Self::Local(id),
        }
    }
}

impl From<core::MessageView> for MessageView {
    fn from(msg: core::MessageView) -> Self {
        let core::MessageView {
            key,
            from_me,
            sender,
            body,
            at,
            edited,
            reply,
            reactions,
            attachments,
            send_state,
            delivery,
            thread_id,
            thread_reply_count,
        } = msg;
        Self {
            key: key.into(),
            from_me,
            sender,
            body: body.into(),
            at: at.as_millisecond(),
            edited,
            reply: reply.map(Into::into),
            reactions: reactions.into_iter().map(Into::into).collect(),
            attachments: attachments.into_iter().map(Into::into).collect(),
            send_state: send_state.map(Into::into),
            delivery: delivery.map(Into::into),
            thread_id,
            thread_reply_count,
        }
    }
}

impl From<core::Body> for Body {
    fn from(body: core::Body) -> Self {
        match body {
            core::Body::Text(text) => Self::Text(text),
            core::Body::Unsent => Self::Unsent,
            core::Body::Unsupported => Self::Unsupported,
        }
    }
}

impl From<core::ReplyView> for ReplyView {
    fn from(reply: core::ReplyView) -> Self {
        match reply {
            core::ReplyView::Quote(text) => Self::Quote(text),
            core::ReplyView::Unknown => Self::Unknown,
        }
    }
}

impl From<core::ReactionCount> for ReactionCount {
    fn from(reaction: core::ReactionCount) -> Self {
        let core::ReactionCount { kind, count, mine } = reaction;
        Self {
            kind,
            count: usize_to_u64(count),
            mine,
        }
    }
}

impl From<core::AttachmentView> for AttachmentView {
    fn from(att: core::AttachmentView) -> Self {
        let core::AttachmentView {
            kind,
            name,
            bytes,
            preview,
        } = att;
        Self {
            kind: kind.into(),
            name,
            bytes,
            preview: preview.into(),
        }
    }
}

impl From<core::AttachmentKind> for AttachmentKind {
    fn from(kind: core::AttachmentKind) -> Self {
        match kind {
            core::AttachmentKind::Photo => Self::Photo,
            core::AttachmentKind::File => Self::File,
            core::AttachmentKind::Missing => Self::Missing,
        }
    }
}

impl From<core::PreviewState> for PreviewState {
    fn from(state: core::PreviewState) -> Self {
        match state {
            core::PreviewState::None => Self::None,
            core::PreviewState::Loading => Self::Loading,
            core::PreviewState::Ready(path) => Self::Ready(path.to_string_lossy().into_owned()),
            core::PreviewState::Failed(reason) => Self::Failed(reason),
        }
    }
}

impl From<core::SendState> for SendState {
    fn from(state: core::SendState) -> Self {
        match state {
            core::SendState::Uploading => Self::Uploading,
            core::SendState::Sending => Self::Sending,
            core::SendState::Sent => Self::Sent,
            core::SendState::NotSent => Self::NotSent,
            core::SendState::MaybeSent => Self::MaybeSent,
        }
    }
}

impl From<core::DeliveryStatus> for DeliveryStatus {
    fn from(status: core::DeliveryStatus) -> Self {
        match status {
            core::DeliveryStatus::Delivered { at } => Self::Delivered {
                at: at.map(Timestamp::as_millisecond),
            },
            core::DeliveryStatus::Read { at } => Self::Read {
                at: at.map(Timestamp::as_millisecond),
            },
            core::DeliveryStatus::SentAsSms => Self::SentAsSms,
            core::DeliveryStatus::Failed => Self::Failed,
        }
    }
}

impl From<core::AttachmentState> for AttachmentState {
    fn from(state: core::AttachmentState) -> Self {
        match state {
            core::AttachmentState::Fetching { done, total } => Self::Fetching { done, total },
            core::AttachmentState::Opened => Self::Opened,
            core::AttachmentState::Failed(err) => Self::Failed(format_attach_error(&err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use jiff::Timestamp;
    use serde_json::json;
    use tapback_core::attach::AttachError;
    use tapback_core::config::{CacheConfig, Platform};
    use tapback_core::session::{self as core, SessionOptions, Timing};
    use tapback_core::stage::MAX_UPLOAD_BYTES;
    use tapback_core::test_support::{FakeFileStager, FakeImsg, NoOpener, fixture};

    use super::*;

    fn sample_ts() -> Timestamp {
        Timestamp::from_millisecond(1_700_000_000_123).expect("valid timestamp")
    }

    fn sample_core_message() -> core::MessageView {
        core::MessageView {
            key: core::MessageKey::Row(101),
            from_me: true,
            sender: Some("+15555550101".to_owned()),
            body: core::Body::Text("hello synthetic".to_owned()),
            at: sample_ts(),
            edited: true,
            reply: Some(core::ReplyView::Quote("original text".to_owned())),
            reactions: vec![core::ReactionCount {
                kind: "love".to_owned(),
                count: 2,
                mine: true,
            }],
            attachments: vec![
                core::AttachmentView {
                    kind: core::AttachmentKind::Photo,
                    name: "photo.jpg".to_owned(),
                    bytes: Some(2048),
                    preview: core::PreviewState::Ready(PathBuf::from("/tmp/previews/p.jpg")),
                },
                core::AttachmentView {
                    kind: core::AttachmentKind::File,
                    name: "doc.pdf".to_owned(),
                    bytes: Some(4096),
                    preview: core::PreviewState::None,
                },
                core::AttachmentView {
                    kind: core::AttachmentKind::Missing,
                    name: "gone.png".to_owned(),
                    bytes: None,
                    preview: core::PreviewState::Failed("missing".to_owned()),
                },
            ],
            send_state: Some(core::SendState::Sending),
            delivery: Some(core::DeliveryStatus::Read {
                at: Some(sample_ts()),
            }),
            thread_id: Some("M1".to_owned()),
            thread_reply_count: 3,
        }
    }

    #[test]
    fn action_round_trips_every_variant() {
        let ts = sample_ts();
        let all = vec![
            core::Action::OpenChat { chat_id: 1 },
            core::Action::OpenChatAt {
                chat_id: 2,
                message_id: 3,
                at: ts,
            },
            core::Action::CloseChat,
            core::Action::StartDirect {
                to: "+15555550199".to_owned(),
            },
            core::Action::CloseDirect,
            core::Action::LoadOlder,
            core::Action::LoadNewer,
            core::Action::JumpToLatest,
            core::Action::Seen { chat_id: 4 },
            core::Action::SendText {
                text: "synthetic hello".to_owned(),
            },
            core::Action::SendAttachment {
                path: PathBuf::from("/tmp/synthetic.png"),
                text: Some("caption".to_owned()),
            },
            core::Action::SendAttachment {
                path: PathBuf::from("/tmp/plain.pdf"),
                text: None,
            },
            core::Action::OpenAttachment {
                message_id: 5,
                index: 1,
            },
            core::Action::LoadPreview {
                message_id: 6,
                index: 2,
            },
            core::Action::Reconnect,
            core::Action::SearchMessages {
                query: "coffee".to_owned(),
                chat_id: Some(7),
            },
            core::Action::ClearSearch,
            core::Action::PrefetchChats {
                chat_ids: vec![8, 9, 10],
            },
        ];
        assert_eq!(all.len(), 18);

        for core_action in all {
            let ffi_action = Action::from(core_action.clone());
            if let Action::OpenChatAt { at, .. } = &ffi_action {
                assert_eq!(*at, ts.as_millisecond());
            }
            let round_tripped = core::Action::from(ffi_action);
            assert_eq!(round_tripped, core_action);
        }

        let clamped_min = core::Action::from(Action::OpenChatAt {
            chat_id: 1,
            message_id: 2,
            at: i64::MIN,
        });
        assert_eq!(
            clamped_min,
            core::Action::OpenChatAt {
                chat_id: 1,
                message_id: 2,
                at: Timestamp::MIN,
            }
        );
        let clamped_max = core::Action::from(Action::OpenChatAt {
            chat_id: 1,
            message_id: 2,
            at: i64::MAX,
        });
        assert_eq!(
            clamped_max,
            core::Action::OpenChatAt {
                chat_id: 1,
                message_id: 2,
                at: Timestamp::MAX,
            }
        );
    }

    #[test]
    fn event_and_view_conversions_cover_every_variant() {
        let ts = sample_ts();
        let ms = ts.as_millisecond();
        assert_link_conversions();
        assert_chat_conversions(ts, ms);
        assert_conversation_conversions(ts, ms);
        assert_direct_conversation_conversions();
        assert_attachment_conversions();
        assert_misc_event_conversions(ts, ms);
    }

    fn assert_link_conversions() {
        let link_events = vec![
            core::Event::Link(core::LinkState::Connecting),
            core::Event::Link(core::LinkState::Connected),
            core::Event::Link(core::LinkState::Reconnecting {
                attempt: 3,
                retry_in: Duration::from_millis(4500),
            }),
            core::Event::Link(core::LinkState::Failed {
                reason: core::FailReason::MissingMethod("chats.list".to_owned()),
            }),
            core::Event::Link(core::LinkState::Failed {
                reason: core::FailReason::Incompatible {
                    method: "messages.history".to_owned(),
                },
            }),
            core::Event::Link(core::LinkState::Failed {
                reason: core::FailReason::ImsgNotFound,
            }),
            core::Event::Link(core::LinkState::Failed {
                reason: core::FailReason::SshNotFound,
            }),
            core::Event::Link(core::LinkState::Failed {
                reason: core::FailReason::SshRefused {
                    detail: vec!["Permission denied".to_owned()],
                },
            }),
        ];
        assert_eq!(
            link_events.into_iter().map(Event::from).collect::<Vec<_>>(),
            vec![
                Event::Link(LinkState::Connecting),
                Event::Link(LinkState::Connected),
                Event::Link(LinkState::Reconnecting {
                    attempt: 3,
                    retry_in: 4500,
                }),
                Event::Link(LinkState::Failed {
                    reason: FailReason::MissingMethod("chats.list".to_owned()),
                }),
                Event::Link(LinkState::Failed {
                    reason: FailReason::Incompatible {
                        method: "messages.history".to_owned(),
                    },
                }),
                Event::Link(LinkState::Failed {
                    reason: FailReason::ImsgNotFound,
                }),
                Event::Link(LinkState::Failed {
                    reason: FailReason::SshNotFound,
                }),
                Event::Link(LinkState::Failed {
                    reason: FailReason::SshRefused {
                        detail: vec!["Permission denied".to_owned()],
                    },
                }),
            ]
        );
    }

    fn assert_chat_conversions(ts: Timestamp, ms: i64) {
        let chats = core::Event::Chats(vec![
            core::ChatView {
                id: 1,
                guid: "iMessage;-;+15555550101".to_owned(),
                title: "Alex Example".to_owned(),
                last_message_at: Some(ts),
                last_message_preview: Some("You: hi".to_owned()),
                unread: true,
                is_group: false,
                known_contact: true,
                search_terms: "+15555550101 Alex Example".to_owned(),
            },
            core::ChatView {
                id: 2,
                guid: "iMessage;+;chat000000000000001".to_owned(),
                title: "Group".to_owned(),
                last_message_at: None,
                last_message_preview: None,
                unread: false,
                is_group: true,
                known_contact: false,
                search_terms: "Group".to_owned(),
            },
        ]);
        assert_eq!(
            Event::from(chats),
            Event::Chats(vec![
                ChatView {
                    id: 1,
                    guid: "iMessage;-;+15555550101".to_owned(),
                    title: "Alex Example".to_owned(),
                    last_message_at: Some(ms),
                    last_message_preview: Some("You: hi".to_owned()),
                    unread: true,
                    is_group: false,
                    known_contact: true,
                    search_terms: "+15555550101 Alex Example".to_owned(),
                },
                ChatView {
                    id: 2,
                    guid: "iMessage;+;chat000000000000001".to_owned(),
                    title: "Group".to_owned(),
                    last_message_at: None,
                    last_message_preview: None,
                    unread: false,
                    is_group: true,
                    known_contact: false,
                    search_terms: "Group".to_owned(),
                },
            ])
        );
    }

    fn assert_conversation_conversions(ts: Timestamp, ms: i64) {
        let mut msg2 = sample_core_message();
        msg2.key = core::MessageKey::Local(9);
        msg2.body = core::Body::Unsent;
        msg2.reply = Some(core::ReplyView::Unknown);
        msg2.attachments = vec![core::AttachmentView {
            kind: core::AttachmentKind::Photo,
            name: "loading.jpg".to_owned(),
            bytes: None,
            preview: core::PreviewState::Loading,
        }];
        msg2.send_state = Some(core::SendState::Uploading);
        msg2.delivery = Some(core::DeliveryStatus::Delivered { at: Some(ts) });

        let mut msg3 = sample_core_message();
        msg3.body = core::Body::Unsupported;
        msg3.reply = None;
        msg3.send_state = Some(core::SendState::Sent);
        msg3.delivery = Some(core::DeliveryStatus::SentAsSms);

        let mut msg4 = sample_core_message();
        msg4.send_state = Some(core::SendState::NotSent);
        msg4.delivery = Some(core::DeliveryStatus::Failed);

        let mut msg5 = sample_core_message();
        msg5.send_state = Some(core::SendState::MaybeSent);
        msg5.delivery = Some(core::DeliveryStatus::Read { at: None });

        let conv = core::Event::Conversation(Some(core::ConversationView {
            chat_id: 1,
            title: "Alex Example".to_owned(),
            is_group: false,
            messages: vec![sample_core_message(), msg2, msg3, msg4, msg5],
            has_older: true,
            loading_older: false,
            has_newer: false,
            loading_newer: true,
            can_send: true,
        }));
        match Event::from(conv) {
            Event::Conversation(Some(view)) => {
                assert_eq!(view.chat_id, 1);
                assert_eq!(view.messages.len(), 5);
                assert_eq!(view.messages[0].key, MessageKey::Row(101));
                assert_eq!(view.messages[0].at, ms);
                assert_eq!(
                    view.messages[0].body,
                    Body::Text("hello synthetic".to_owned())
                );
                assert_eq!(
                    view.messages[0].reply,
                    Some(ReplyView::Quote("original text".to_owned()))
                );
                assert_eq!(view.messages[0].reactions[0].count, 2);
                assert_eq!(view.messages[0].attachments[0].kind, AttachmentKind::Photo);
                assert_eq!(
                    view.messages[0].attachments[0].preview,
                    PreviewState::Ready("/tmp/previews/p.jpg".to_owned())
                );
                assert_eq!(view.messages[0].attachments[1].kind, AttachmentKind::File);
                assert_eq!(view.messages[0].attachments[1].preview, PreviewState::None);
                assert_eq!(
                    view.messages[0].attachments[2].kind,
                    AttachmentKind::Missing
                );
                assert_eq!(
                    view.messages[0].attachments[2].preview,
                    PreviewState::Failed("missing".to_owned())
                );
                assert_eq!(view.messages[0].send_state, Some(SendState::Sending));
                assert_eq!(
                    view.messages[0].delivery,
                    Some(DeliveryStatus::Read { at: Some(ms) })
                );
                assert_eq!(view.messages[0].thread_id.as_deref(), Some("M1"));
                assert_eq!(view.messages[0].thread_reply_count, 3);

                assert_eq!(view.messages[1].key, MessageKey::Local(9));
                assert_eq!(view.messages[1].body, Body::Unsent);
                assert_eq!(view.messages[1].reply, Some(ReplyView::Unknown));
                assert_eq!(
                    view.messages[1].attachments[0].preview,
                    PreviewState::Loading
                );
                assert_eq!(view.messages[1].send_state, Some(SendState::Uploading));
                assert_eq!(
                    view.messages[1].delivery,
                    Some(DeliveryStatus::Delivered { at: Some(ms) })
                );

                assert_eq!(view.messages[2].body, Body::Unsupported);
                assert_eq!(view.messages[2].send_state, Some(SendState::Sent));
                assert_eq!(view.messages[2].delivery, Some(DeliveryStatus::SentAsSms));

                assert_eq!(view.messages[3].send_state, Some(SendState::NotSent));
                assert_eq!(view.messages[3].delivery, Some(DeliveryStatus::Failed));

                assert_eq!(view.messages[4].send_state, Some(SendState::MaybeSent));
                assert_eq!(
                    view.messages[4].delivery,
                    Some(DeliveryStatus::Read { at: None })
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(
            Event::from(core::Event::Conversation(None)),
            Event::Conversation(None)
        );
    }

    fn assert_direct_conversation_conversions() {
        let direct = core::Event::DirectConversation(Some(core::DirectConversationView {
            to: "+15555550199".to_owned(),
            messages: vec![sample_core_message()],
            can_send: true,
        }));
        match Event::from(direct) {
            Event::DirectConversation(Some(view)) => {
                assert_eq!(view.to, "+15555550199");
                assert_eq!(view.messages.len(), 1);
                assert!(view.can_send);
            }
            other => panic!("unexpected direct event: {other:?}"),
        }
        assert_eq!(
            Event::from(core::Event::DirectConversation(None)),
            Event::DirectConversation(None)
        );
    }

    fn assert_attachment_conversions() {
        let att_states = vec![
            core::Event::Attachment {
                message_id: 10,
                index: 0,
                state: core::AttachmentState::Fetching {
                    done: 50,
                    total: Some(100),
                },
            },
            core::Event::Attachment {
                message_id: 10,
                index: 1,
                state: core::AttachmentState::Opened,
            },
            core::Event::Attachment {
                message_id: 10,
                index: 2,
                state: core::AttachmentState::Failed(AttachError::Missing),
            },
            core::Event::Attachment {
                message_id: 10,
                index: 3,
                state: core::AttachmentState::Failed(AttachError::OutsideMessages),
            },
            core::Event::Attachment {
                message_id: 10,
                index: 4,
                state: core::AttachmentState::Failed(AttachError::Fetch("timeout".to_owned())),
            },
            core::Event::Attachment {
                message_id: 10,
                index: 5,
                state: core::AttachmentState::Failed(AttachError::Open("no viewer".to_owned())),
            },
        ];
        assert_eq!(
            att_states.into_iter().map(Event::from).collect::<Vec<_>>(),
            vec![
                Event::Attachment {
                    message_id: 10,
                    index: 0,
                    state: AttachmentState::Fetching {
                        done: 50,
                        total: Some(100),
                    },
                },
                Event::Attachment {
                    message_id: 10,
                    index: 1,
                    state: AttachmentState::Opened,
                },
                Event::Attachment {
                    message_id: 10,
                    index: 2,
                    state: AttachmentState::Failed(AttachError::Missing.to_string()),
                },
                Event::Attachment {
                    message_id: 10,
                    index: 3,
                    state: AttachmentState::Failed(AttachError::OutsideMessages.to_string()),
                },
                Event::Attachment {
                    message_id: 10,
                    index: 4,
                    state: AttachmentState::Failed(
                        AttachError::Fetch("timeout".to_owned()).to_string()
                    ),
                },
                Event::Attachment {
                    message_id: 10,
                    index: 5,
                    state: AttachmentState::Failed(
                        AttachError::Open("no viewer".to_owned()).to_string()
                    ),
                },
            ]
        );
    }

    fn assert_misc_event_conversions(ts: Timestamp, ms: i64) {
        assert_eq!(
            vec![
                core::Event::Notice(core::Notice::DatabaseUnavailable),
                core::Event::Notice(core::Notice::SendBlocked),
                core::Event::Notice(core::Notice::ContactsUnavailable),
                core::Event::Notice(core::Notice::UploadFailed),
                core::Event::ContactsLoading(true),
                core::Event::SearchResults {
                    query: "dinner".to_owned(),
                    results: vec![core::SearchHitView {
                        chat_id: 1,
                        chat_title: "Alex Example".to_owned(),
                        message_id: 22,
                        sender: None,
                        from_me: true,
                        text: "dinner at 7".to_owned(),
                        at: ts,
                    }],
                    unsupported: false,
                    error: None,
                },
                core::Event::SearchResults {
                    query: "old".to_owned(),
                    results: Vec::new(),
                    unsupported: true,
                    error: Some("upgrade imsg".to_owned()),
                },
                core::Event::OpenChatFailed { chat_id: 99 },
                core::Event::Ended {
                    fatal: Some("boom".to_owned()),
                },
                core::Event::Ended { fatal: None },
            ]
            .into_iter()
            .map(Event::from)
            .collect::<Vec<_>>(),
            vec![
                Event::Notice(Notice::DatabaseUnavailable),
                Event::Notice(Notice::SendBlocked),
                Event::Notice(Notice::ContactsUnavailable),
                Event::Notice(Notice::UploadFailed),
                Event::ContactsLoading(true),
                Event::SearchResults {
                    query: "dinner".to_owned(),
                    results: vec![SearchHitView {
                        chat_id: 1,
                        chat_title: "Alex Example".to_owned(),
                        message_id: 22,
                        sender: None,
                        from_me: true,
                        text: "dinner at 7".to_owned(),
                        at: ms,
                    }],
                    unsupported: false,
                    error: None,
                },
                Event::SearchResults {
                    query: "old".to_owned(),
                    results: Vec::new(),
                    unsupported: true,
                    error: Some("upgrade imsg".to_owned()),
                },
                Event::OpenChatFailed { chat_id: 99 },
                Event::Ended {
                    fatal: Some("boom".to_owned()),
                },
                Event::Ended { fatal: None },
            ]
        );
    }

    #[test]
    fn inspect_attachment_validates_files_and_classifies_kind() {
        let dir = tempfile::tempdir().unwrap();

        let png = dir.path().join("shot.PNG");
        fs::write(&png, b"1234").unwrap();
        let info = inspect_attachment(png.to_string_lossy().into_owned()).unwrap();
        assert_eq!(info.kind, AttachmentKind::Photo);
        assert_eq!(info.name, "shot.PNG");
        assert_eq!(info.bytes, 4);
        assert_eq!(PathBuf::from(&info.path), fs::canonicalize(&png).unwrap());

        let heic = dir.path().join("IMG_0001.heic");
        fs::write(&heic, b"12").unwrap();
        let info = inspect_attachment(heic.to_string_lossy().into_owned()).unwrap();
        assert_eq!(info.kind, AttachmentKind::Photo);

        let doc = dir.path().join("notes.pdf");
        fs::write(&doc, b"pdf").unwrap();
        let info = inspect_attachment(doc.to_string_lossy().into_owned()).unwrap();
        assert_eq!(info.kind, AttachmentKind::File);
        assert_eq!(info.name, "notes.pdf");

        let missing = dir.path().join("missing.png");
        assert!(inspect_attachment(missing.to_string_lossy().into_owned()).is_err());
        assert!(inspect_attachment(dir.path().to_string_lossy().into_owned()).is_err());

        let empty = dir.path().join("empty.png");
        fs::write(&empty, b"").unwrap();
        assert!(inspect_attachment(empty.to_string_lossy().into_owned()).is_err());

        let huge = dir.path().join("huge.bin");
        File::create(&huge)
            .unwrap()
            .set_len(MAX_UPLOAD_BYTES + 1)
            .unwrap();
        assert!(inspect_attachment(huge.to_string_lossy().into_owned()).is_err());
    }

    #[test]
    fn save_clipboard_image_writes_private_file_and_rejects_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic".to_vec();
        let saved = save_clipboard_image_in(dir.path(), &bytes, "png").unwrap();
        let saved_path = PathBuf::from(&saved.path);
        let expected_dir = fs::canonicalize(dir.path()).unwrap().join("clipboard");
        assert_eq!(saved_path.parent(), Some(expected_dir.as_path()));
        assert!(saved.name.starts_with("clipboard-"));
        assert_eq!(
            Path::new(&saved.name).extension().and_then(|e| e.to_str()),
            Some("png")
        );
        assert_eq!(saved.bytes, u64::try_from(bytes.len()).unwrap());
        assert_eq!(saved.kind, AttachmentKind::Photo);
        assert_eq!(fs::read(&saved_path).unwrap(), bytes);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(&expected_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        for (input_ext, normalized) in [("jpg", "jpg"), ("JPEG", "jpeg")] {
            let info = save_clipboard_image_in(dir.path(), b"img-bytes", input_ext).unwrap();
            assert_eq!(
                Path::new(&info.name).extension().and_then(|e| e.to_str()),
                Some(normalized)
            );
            assert_eq!(info.kind, AttachmentKind::Photo);
        }

        assert!(save_clipboard_image(Vec::new(), "png".to_owned()).is_err());
        let oversized = vec![0u8; usize::try_from(MAX_UPLOAD_BYTES).unwrap() + 1];
        assert!(save_clipboard_image(oversized, "png".to_owned()).is_err());
        assert!(save_clipboard_image(b"gif".to_vec(), "gif".to_owned()).is_err());
        assert!(save_clipboard_image(b"x".to_vec(), String::new()).is_err());
        assert!(save_clipboard_image(b"x".to_vec(), "../png".to_owned()).is_err());
    }

    #[test]
    fn handles_match_and_validate_direct_handle() {
        assert!(handles_match(
            "+15555550101".to_owned(),
            "(555) 555-0101".to_owned()
        ));
        assert!(handles_match(
            "Sam@Example.com".to_owned(),
            "sam@example.com".to_owned()
        ));
        assert!(!handles_match(
            "+15555550101".to_owned(),
            "+15555550102".to_owned()
        ));

        assert_eq!(
            validate_direct_handle(" (555) 555-0199 ".to_owned()),
            Some("(555) 555-0199".to_owned())
        );
        assert_eq!(
            validate_direct_handle("  alex@example.com  ".to_owned()),
            Some("alex@example.com".to_owned())
        );
        for bad in [
            "",
            "   ",
            "12",
            "abc",
            "a@b@c",
            "@example.com",
            "alex@",
            "alex example@example.com",
            "5555550101\n",
            "alex@example.com\0",
        ] {
            assert_eq!(validate_direct_handle(bad.to_owned()), None, "for {bad:?}");
        }
    }

    #[test]
    fn open_emits_fatal_event_on_config_error() {
        let conflict = Session::open(OpenOptions {
            host: Some("mac.example.com".to_owned()),
            local: true,
            read_only: false,
            log_path: None,
        });
        conflict.send(Action::Reconnect);
        match conflict.next_event() {
            Some(Event::Ended { fatal: Some(msg) }) => assert_ne!(msg, ""),
            other => panic!("expected fatal Ended, got {other:?}"),
        }
        assert_eq!(conflict.next_event(), None);
        conflict.close();
        conflict.send(Action::CloseChat);
        assert_eq!(conflict.next_event(), None);

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");
        let cfg_dir = dir.path().join("cfg");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("config.toml"), "not = [valid").unwrap();

        let bad_toml = Session::open_with(
            &OpenOptions::default(),
            &cfg_dir,
            &state_dir,
            &cache_dir,
            Platform::Other,
            &|_| None,
        );
        match bad_toml.next_event() {
            Some(Event::Ended { fatal: Some(msg) }) => assert_ne!(msg, ""),
            other => panic!("expected fatal Ended for bad TOML, got {other:?}"),
        }
        assert_eq!(bad_toml.next_event(), None);

        fs::remove_file(cfg_dir.join("config.toml")).unwrap();
        let no_host = Session::open_with(
            &OpenOptions::default(),
            &cfg_dir,
            &state_dir,
            &cache_dir,
            Platform::Other,
            &|_| None,
        );
        match no_host.next_event() {
            Some(Event::Ended { fatal: Some(msg) }) => assert_ne!(msg, ""),
            other => panic!("expected fatal Ended for missing host, got {other:?}"),
        }
        assert_eq!(no_host.next_event(), None);

        let bad_log = Session::open_with(
            &OpenOptions {
                host: Some("mac.example.com".to_owned()),
                local: false,
                read_only: false,
                log_path: Some(
                    dir.path()
                        .join("missing-parent")
                        .join("protocol.log")
                        .to_string_lossy()
                        .into_owned(),
                ),
            },
            &cfg_dir,
            &state_dir,
            &cache_dir,
            Platform::Other,
            &|_| None,
        );
        match bad_log.next_event() {
            Some(Event::Ended { fatal: Some(msg) }) => assert_ne!(msg, ""),
            other => panic!("expected fatal Ended for bad log path, got {other:?}"),
        }
        assert_eq!(bad_log.next_event(), None);
    }

    #[test]
    fn open_always_enables_inline_photos_despite_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join("cfg");
        let state_dir = dir.path().join("state");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("config.toml"),
            "[photos]\ninline = false\nprefetch_max_mb = 7\n",
        )
        .unwrap();

        let opts = build_session_options(
            &OpenOptions {
                host: None,
                local: true,
                read_only: true,
                log_path: None,
            },
            &cfg_dir,
            &state_dir,
            &cache_dir,
            Platform::Other,
            &|name| (name == "imsg").then(|| PathBuf::from("/usr/bin/imsg")),
        )
        .unwrap();

        let previews = opts.previews.expect("inline photos must be enabled");
        assert_eq!(previews.prefetch_max_bytes, 7 * 1024 * 1024);
        assert!(opts.read_only);
        assert_eq!(opts.state_dir, state_dir);
        assert_eq!(opts.cache_dir, cache_dir);

        let ssh_opts = build_session_options(
            &OpenOptions {
                host: Some("mac.example.com".to_owned()),
                local: false,
                read_only: false,
                log_path: None,
            },
            &cfg_dir,
            &state_dir,
            &cache_dir,
            Platform::Other,
            &|_| None,
        )
        .unwrap();
        let ssh_previews = ssh_opts.previews.expect("ssh inline photos enabled");
        assert_eq!(ssh_previews.prefetch_max_bytes, 7 * 1024 * 1024);
        assert!(ssh_opts.fetcher.is_some());
    }

    #[test]
    fn find_program_skips_relative_dirs_and_non_executables() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let imsg = bin.join("imsg");
        fs::write(&imsg, b"#!/bin/sh\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                find_program(Some(bin.as_os_str()), "imsg"),
                None,
                "non-executable file should be skipped"
            );
            fs::set_permissions(&imsg, fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert_eq!(find_program(Some(OsStr::new("relative/bin")), "imsg"), None);
        let path_env = std::env::join_paths([Path::new("rel"), bin.as_path()]).unwrap();
        assert_eq!(find_program(Some(&path_env), "imsg"), Some(imsg.clone()));
        assert_eq!(find_program(None, imsg.to_str().unwrap()), Some(imsg));
        assert_eq!(find_program(Some(OsStr::new("")), "missing"), None);
    }

    #[test]
    fn find_program_windows_falls_back_to_exe_when_extension_missing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let ssh_exe = bin.join("ssh.exe");
        fs::write(&ssh_exe, b"synthetic").unwrap();
        let cmd_exe = bin.join("tool.cmd.exe");
        fs::write(&cmd_exe, b"synthetic").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&ssh_exe, &cmd_exe] {
                fs::set_permissions(f, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        let path_env = std::env::join_paths([&bin]).unwrap();
        assert_eq!(
            find_program_with(Some(&path_env), "ssh", true),
            Some(ssh_exe.clone())
        );
        assert_eq!(find_program_with(Some(&path_env), "ssh", false), None);

        let abs_without_ext = bin.join("ssh");
        assert_eq!(
            find_program_with(None, abs_without_ext.to_str().unwrap(), true),
            Some(ssh_exe.clone())
        );
        assert_eq!(
            find_program_with(None, abs_without_ext.to_str().unwrap(), false),
            None
        );

        // Explicit extension is not rewritten to .exe.
        assert_eq!(find_program_with(Some(&path_env), "tool.cmd", true), None);
        assert_eq!(
            find_program_with(Some(&path_env), "ssh.exe", true),
            Some(ssh_exe)
        );
    }

    #[test]
    fn session_drives_fake_imsg_end_to_end() {
        const WAIT: Duration = Duration::from_secs(5);
        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply("messages.history", fixture("history-direct.json"));
        let dir = tempfile::tempdir().unwrap();
        let options = SessionOptions {
            spawner: Arc::new(fake),
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(FakeFileStager::default()),
            state_dir: dir.path().join("state"),
            cache_dir: dir.path().join("cache"),
            read_only: false,
            log: None,
            timing: Timing {
                tick: Duration::from_millis(5),
                chats_refresh: Duration::from_secs(600),
                ..Timing::default()
            },
            previews: None,
            cache: CacheConfig::default(),
        };
        let session = Session::from_core(core::Session::open(options));
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let reader = Arc::clone(&session);
        let handle = std::thread::spawn(move || {
            while let Some(event) = reader.next_event() {
                if ev_tx.send(event).is_err() {
                    break;
                }
            }
        });
        let next = || ev_rx.recv_timeout(WAIT).expect("event timeout");

        let mut saw_connected = false;
        let first_chat_id = loop {
            match next() {
                Event::Link(LinkState::Connected) => saw_connected = true,
                Event::Chats(chats) => {
                    assert_ne!(chats.len(), 0);
                    break chats[0].id;
                }
                _ => {}
            }
        };
        assert!(saw_connected);

        session.send(Action::OpenChat {
            chat_id: first_chat_id,
        });
        loop {
            if let Event::Conversation(Some(conv)) = next()
                && conv.chat_id == first_chat_id
                && !conv.messages.is_empty()
            {
                assert_eq!(conv.messages.len(), 3);
                break;
            }
        }

        session.close();
        loop {
            if let Event::Ended { fatal } = next() {
                assert_eq!(fatal, None);
                break;
            }
        }
        handle.join().unwrap();
        assert_eq!(session.next_event(), None);
    }
}
