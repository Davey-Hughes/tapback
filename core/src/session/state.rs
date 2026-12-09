//! The session's state machine: inputs in, effects out. It never blocks, spawns or reads a clock;
//! the runner passes the time in with every input and carries out the effects in order.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::views::{FetchJob, FetchOutcome};
use super::{
    Action, AttachmentKind, AttachmentView, Body, ChatView, ConversationView, Event, FailReason,
    LinkState, MessageKey, MessageView, Notice, ReactionCount, ReplyView, SeenMap, Timing,
};
use crate::imsg::link::{LinkError, LinkEvent};
use crate::imsg::types::{
    Attachment, Chat, Message, Notification, Reaction, RpcError, Status, strip_part_prefix,
};

/// The methods tapback cannot work without, checked against `status.methods`. Only that list
/// counts: `supported_methods` also names bridge methods, which fail without the bridge.
const REQUIRED_METHODS: [&str; 4] = ["chats.list", "messages.history", "watch.subscribe", "send"];
/// How many chats `chats.list` asks for. imsg returns 20 by default and has no offset, so this is
/// the whole list tapback can show.
const CHATS_LIMIT: u32 = 100;
/// How many messages one `messages.history` page asks for.
const HISTORY_LIMIT: usize = 50;
/// The reactor of the user's own reactions.
const ME: &str = "me";
/// iMessage's stand-in for an attachment in a message's text.
const ATTACHMENT_PLACEHOLDER: char = '\u{FFFC}';
/// The tapback kinds imsg names; any other kind is shown by its emoji.
const TAPBACKS: [&str; 6] = ["love", "like", "dislike", "laugh", "emphasis", "question"];
/// How much of an answered message a reply quotes.
const QUOTE_CHARS: usize = 60;

/// What the state starts from.
pub(crate) struct StateConfig {
    pub timing: Timing,
    /// Never send, for dev runs against a real Mac.
    pub read_only: bool,
    /// imsg runs over ssh, so an attachment is copied here before it opens.
    pub remote: bool,
    /// The seen map as loaded when the session opened.
    pub seen: SeenMap,
}

/// When an input happened. `mono` drives every deadline, so a wall clock that jumps cannot fire
/// or stall one; `wall` stamps what the user sees.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Now {
    pub mono: Instant,
    #[expect(dead_code, reason = "read once the state stamps rows it makes itself")]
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
    #[expect(
        dead_code,
        reason = "attachment copies have no effect on the state yet"
    )]
    Fetch(FetchOutcome),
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
    /// Copy an attachment, then send `Fetch` with how it went.
    #[expect(dead_code, reason = "the state does not copy attachments yet")]
    Fetch(FetchJob),
    /// Open a file with the user's opener.
    #[expect(dead_code, reason = "the state does not open attachments yet")]
    Open(PathBuf),
}

/// What a request was for, so its answer reaches the code that asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tag {
    Status(StatusFor),
    Subscribe,
    ChatsList,
    ChatsGet(i64),
    History {
        chat_id: i64,
        older: bool,
        /// Which opening of the chat asked, so an answer to an earlier opening cannot change
        /// the current one.
        open: u64,
    },
    /// A send, by the local id of the row that shows it.
    #[expect(dead_code, reason = "the state does not send yet")]
    Send {
        local: u64,
    },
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
    /// Stopped for good: retrying cannot fix what went wrong.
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
}

/// A message of the open chat, reduced to what the views need.
struct Loaded {
    id: i64,
    guid: String,
    created_at: Timestamp,
    from_me: bool,
    sender: Option<String>,
    /// With the attachment placeholder character stripped; empty when blank.
    text: String,
    unsent: bool,
    edited: bool,
    reply_to: Option<String>,
    reactions: Vec<ReactionEntry>,
    attachments: Vec<Attachment>,
}

/// The chat the window has open.
// Each flag is a separate fact about the chat's paging, so none folds into another.
#[allow(clippy::struct_excessive_bools)]
struct Open {
    chat_id: i64,
    /// Counts openings across the session; carried in history requests.
    generation: u64,
    title: String,
    is_group: bool,
    /// Oldest first.
    messages: Vec<Loaded>,
    /// The first page has arrived, so `has_older` means something.
    loaded: bool,
    has_older: bool,
    loading_older: bool,
}

/// The session's state: how far the link has come and what the window has been shown.
pub(crate) struct State {
    timing: Timing,
    read_only: bool,
    #[expect(dead_code, reason = "read once the state opens attachments")]
    remote: bool,
    seen: SeenMap,
    phase: Phase,
    contacts: Contacts,
    /// The last chat list from imsg, newest first.
    chats: Vec<Chat>,
    /// Handle to name, learned from messages' `sender_name`, for titling unnamed groups.
    names: HashMap<String, String>,
    /// The chat list last emitted, so an unchanged one is not sent again. `None` until the
    /// first, so even an empty first list reaches the window.
    shown: Option<Vec<ChatView>>,
    /// The highest new-row id seen. A new subscription resumes after it, so no row is lost
    /// across a reconnect.
    max_rowid: Option<i64>,
    open: Option<Open>,
    /// Whether this link's imsg lists `chats.get`, which an older one may not.
    chats_get: bool,
    /// Chats a new row named that the list does not hold, until their fetch is answered.
    held: HashMap<i64, Held>,
    /// How many chats have been opened, which numbers each opening.
    opened: u64,
    /// The conversation last emitted, so an unchanged one is not sent again.
    shown_conversation: Option<ConversationView>,
    /// `chats.list` requests not yet answered.
    lists_waiting: usize,
    /// When the chat list is fetched again; moved on whenever one is asked for.
    next_refresh: Option<Instant>,
}

impl State {
    pub(crate) fn new(config: StateConfig) -> Self {
        Self {
            timing: config.timing,
            read_only: config.read_only,
            remote: config.remote,
            seen: config.seen,
            phase: Phase::Starting,
            contacts: Contacts::Unknown,
            chats: Vec::new(),
            names: HashMap::new(),
            shown: None,
            max_rowid: None,
            open: None,
            chats_get: false,
            held: HashMap::new(),
            opened: 0,
            shown_conversation: None,
            lists_waiting: 0,
            next_refresh: None,
        }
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
        let tick = matches!(input, Input::Tick);
        match input {
            Input::LinkStarted => {
                self.phase = Phase::Checking;
                out.push(request("status", None, Tag::Status(StatusFor::Startup)));
            }
            Input::SpawnFailed { not_found: true } => {
                // A missing program does not appear on a retry.
                self.fail(FailReason::ImsgNotFound, &mut out);
            }
            Input::SpawnFailed { not_found: false } => self.retry_later(now, &mut out),
            Input::Link(LinkEvent::Ended { .. }) => {
                // A link the state stopped ends too, and before `LinkStarted` no link it wants
                // exists yet: only losing one it still wanted retries.
                if !matches!(
                    self.phase,
                    Phase::Starting | Phase::Retrying { .. } | Phase::Failed
                ) {
                    self.retry_later(now, &mut out);
                }
            }
            Input::Link(LinkEvent::Response { tag, result }) => {
                self.response(tag, result, now, &mut out);
            }
            Input::Tick => self.tick(now, &mut out),
            Input::Action(action) => self.action(&action, &mut out),
            Input::Link(LinkEvent::Notification(notification)) => {
                self.notification(notification, now, &mut out);
            }
            Input::RequestFailed { tag, .. } => self.not_sent(tag, now, &mut out),
            Input::Fetch(_) => {}
            Input::SeenChanged(other) => {
                if self.seen.merge(&other) {
                    self.emit_chats(&mut out);
                }
            }
        }
        // A tick changes nothing the conversation shows, and building it every second for
        // nothing would cost more than the check saves.
        if !tick {
            self.emit_conversation(&mut out);
        }
        out
    }

    fn action(&mut self, action: &Action, out: &mut Vec<Effect>) {
        match action {
            Action::OpenChat { chat_id } => self.open_chat(*chat_id, out),
            Action::CloseChat => {
                if self.open.take().is_some() {
                    self.shown_conversation = None;
                    out.push(Effect::Emit(Event::Conversation(None)));
                }
            }
            Action::LoadOlder => self.load_older(out),
            Action::Seen { chat_id } => self.mark_seen(*chat_id, out),
            Action::SendText { .. } | Action::OpenAttachment { .. } | Action::Reconnect => {}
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

    fn open_chat(&mut self, chat_id: i64, out: &mut Vec<Effect>) {
        // A chat the list does not hold has no title or GUID to show or send to.
        let Some(chat) = self.chats.iter().find(|chat| chat.id == chat_id) else {
            return;
        };
        self.opened += 1;
        self.open = Some(Open {
            chat_id,
            generation: self.opened,
            title: chat_title(chat, &self.names),
            is_group: chat.is_group,
            messages: Vec::new(),
            loaded: false,
            has_older: false,
            loading_older: false,
        });
        self.shown_conversation = None;
        out.push(history_request(chat_id, self.opened, None));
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
            Some(oldest.created_at),
        ));
    }

    /// Asks for the open chat's newest page again, for what a change since it was loaded could
    /// have altered.
    fn reload_open(&self, out: &mut Vec<Effect>) {
        if let Some(open) = &self.open {
            out.push(history_request(open.chat_id, open.generation, None));
        }
    }

    fn history(
        &mut self,
        chat_id: i64,
        older: bool,
        generation: u64,
        result: Option<Value>,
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
        let entries = result.and_then(|mut result| match result.get_mut("messages")?.take() {
            Value::Array(entries) => Some(entries),
            _ => None,
        });
        let Some(entries) = entries else {
            if let Some(open) = &mut self.open {
                open.loading_older &= !older;
            }
            return;
        };
        let full = entries.len() >= HISTORY_LIMIT;
        // Row by row, so one that does not parse cannot fail the page.
        let rows: Vec<Message> = entries
            .iter()
            .filter_map(|entry| Message::deserialize(entry).ok())
            .collect();

        let mut names_changed = false;
        for row in &rows {
            names_changed |= self.learn_name(row);
        }

        let Some(open) = &mut self.open else {
            return;
        };
        let mut added = 0;
        for row in rows {
            let loaded = Loaded::new(row);
            if let Some(known) = open.messages.iter_mut().find(|m| m.id == loaded.id) {
                *known = loaded;
            } else {
                open.messages.push(loaded);
                added += 1;
            }
        }
        // Rows can share a timestamp, so the id settles their order.
        open.messages.sort_by_key(|m| (m.created_at, m.id));
        if older {
            open.loading_older = false;
            open.has_older = full && added > 0;
        } else if !open.loaded {
            open.has_older = full;
        }
        open.loaded = true;

        // A learned name can retitle a group.
        if names_changed {
            self.emit_chats(out);
        }
    }

    /// Emits the open conversation when it differs from the one last emitted.
    fn emit_conversation(&mut self, out: &mut Vec<Effect>) {
        let can_send = self.phase == Phase::Connected && !self.read_only;
        let Some(open) = &mut self.open else {
            return;
        };
        if let Some(chat) = self.chats.iter().find(|chat| chat.id == open.chat_id) {
            open.title = chat_title(chat, &self.names);
            open.is_group = chat.is_group;
        }
        let view = ConversationView {
            chat_id: open.chat_id,
            title: open.title.clone(),
            is_group: open.is_group,
            messages: open
                .messages
                .iter()
                .map(|message| message.view(&open.messages))
                .collect(),
            has_older: open.has_older,
            loading_older: open.loading_older,
            can_send,
        };
        if self.shown_conversation.as_ref() != Some(&view) {
            self.shown_conversation = Some(view.clone());
            out.push(Effect::Emit(Event::Conversation(Some(view))));
        }
    }

    fn response(
        &mut self,
        tag: Tag,
        result: Result<Value, RpcError>,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        match tag {
            Tag::Status(StatusFor::Startup) => self.startup_status(parse(result), now, out),
            Tag::Status(StatusFor::Contacts) => self.contacts_status(parse(result), now, out),
            Tag::Subscribe => self.subscribed(result.is_ok(), now, out),
            Tag::ChatsList => self.chats_listed(result.as_ref().ok(), out),
            Tag::History {
                chat_id,
                older,
                open,
            } => self.history(chat_id, older, open, result.ok(), out),
            Tag::ChatsGet(chat_id) => self.chat_fetched(chat_id, parse(result), out),
            Tag::Send { .. } => {}
        }
    }

    /// A request the runner could not hand to a link: no answer will come, so what waits on it
    /// lets go as it would for an error answer.
    fn not_sent(&mut self, tag: Tag, now: Now, out: &mut Vec<Effect>) {
        match tag {
            Tag::Status(StatusFor::Startup) => self.startup_status(None, now, out),
            Tag::Status(StatusFor::Contacts) => self.contacts_status(None, now, out),
            Tag::Subscribe => self.subscribed(false, now, out),
            Tag::ChatsList => self.chats_listed(None, out),
            Tag::History {
                chat_id,
                older,
                open,
            } => self.history(chat_id, older, open, None, out),
            Tag::ChatsGet(chat_id) => self.chat_fetched(chat_id, None, out),
            Tag::Send { .. } => {}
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
        if let Some(missing) = REQUIRED_METHODS
            .into_iter()
            .find(|required| !status.methods.iter().any(|m| m == required))
        {
            // An imsg without the method will not grow one on a retry.
            self.fail(FailReason::MissingMethod(missing.to_owned()), out);
            out.push(Effect::StopLink);
            return;
        }
        self.chats_get = status.methods.iter().any(|m| m == "chats.get");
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
    }

    fn contacts_status(&mut self, status: Option<Status>, now: Now, out: &mut Vec<Effect>) {
        let Contacts::Polling { waiting, .. } = &mut self.contacts else {
            return;
        };
        *waiting = false;
        if status.is_some_and(|status| status.contacts.available) {
            self.contacts = Contacts::Ready;
            // The list fetched before names loaded titles chats by handle, and the open chat's
            // messages carry handles where names now exist.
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
            out.push(Effect::Emit(Event::Link(LinkState::Connected)));
        } else {
            // Without the watch feed no new message would arrive; a new link subscribes again.
            self.restart(now, out);
        }
    }

    fn chats_listed(&mut self, result: Option<&Value>, out: &mut Vec<Effect>) {
        self.lists_waiting = self.lists_waiting.saturating_sub(1);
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
            return;
        };
        // Chat by chat, so one that does not parse cannot hide the rest.
        let chats: Vec<Chat> = entries
            .iter()
            .filter_map(|entry| Chat::deserialize(entry).ok())
            .collect();
        self.chats = chats;
        self.sort_chats();
        self.emit_chats(out);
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
        self.reload_open(out);
    }

    fn live_row(&mut self, row: Message, now: Now, out: &mut Vec<Effect>) {
        let mut chats_changed = self.learn_name(&row);
        if row.kind.is_some() {
            self.mutate(row);
        } else {
            chats_changed |= self.add_row(row, now, out);
        }
        if chats_changed {
            self.emit_chats(out);
        }
    }

    /// An edit or unsend replaces the loaded row. It is not a new row, so it moves neither the
    /// cursor nor the chat's time.
    fn mutate(&mut self, row: Message) {
        let Some(open) = self
            .open
            .as_mut()
            .filter(|open| open.chat_id == row.chat_id)
        else {
            return;
        };
        let Some(known) = open.messages.iter_mut().find(|m| m.id == row.id) else {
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

    /// A new row: the open chat shows it, and its chat's time and unread count follow. Whether
    /// the chat list changed.
    fn add_row(&mut self, row: Message, now: Now, out: &mut Vec<Effect>) -> bool {
        self.max_rowid = self.max_rowid.max(Some(row.id));
        let chat_id = row.chat_id;
        let created_at = row.created_at;
        let unread = !row.is_from_me && row.is_read != Some(true);
        let is_open = self
            .open
            .as_ref()
            .is_some_and(|open| open.chat_id == chat_id);
        if let Some(open) = self.open.as_mut().filter(|open| open.chat_id == chat_id) {
            if row.is_reaction {
                open.react(&row);
            } else if open.messages.iter().any(|m| m.id == row.id) {
                // A row seen twice, as after a resubscribe, changes nothing.
                return false;
            } else {
                open.messages.push(Loaded::new(row));
                open.messages.sort_by_key(|m| (m.created_at, m.id));
            }
        }
        let Some(chat) = self.chats.iter_mut().find(|chat| chat.id == chat_id) else {
            self.hold(chat_id, created_at, unread, now, out);
            return false;
        };
        // Forward only: a row delivered late must not move its chat down.
        chat.last_message_at = chat.last_message_at.max(Some(created_at));
        if unread && !is_open {
            chat.unread_count = Some(chat.unread_count.unwrap_or(0) + 1);
        }
        self.sort_chats();
        true
    }

    /// Notes a row of a chat the list does not hold, and asks for the chat once.
    fn hold(
        &mut self,
        chat_id: i64,
        created_at: Timestamp,
        unread: bool,
        now: Now,
        out: &mut Vec<Effect>,
    ) {
        let first = !self.held.contains_key(&chat_id);
        let held = self.held.entry(chat_id).or_default();
        held.newest = held.newest.max(Some(created_at));
        held.unread += u32::from(unread);
        if !first {
            return;
        }
        if self.chats_get {
            out.push(request(
                "chats.get",
                Some(json!({"chat_id": chat_id})),
                Tag::ChatsGet(chat_id),
            ));
        } else if self.lists_waiting == 0 {
            self.list_chats(now, out);
        }
    }

    /// The answer to `chats.get`. `chats.get` carries no time or unread count, so the rows held
    /// while it was out supply them. On a failure the next list brings the chat.
    fn chat_fetched(&mut self, chat_id: i64, chat: Option<Chat>, out: &mut Vec<Effect>) {
        let held = self.held.remove(&chat_id);
        let (Some(mut chat), Some(held)) = (chat, held) else {
            return;
        };
        // A list that arrived first already holds the chat.
        if chat.id != chat_id || self.chats.iter().any(|known| known.id == chat_id) {
            return;
        }
        chat.last_message_at = held.newest;
        chat.unread_count = Some(held.unread);
        self.chats.push(chat);
        self.sort_chats();
        self.emit_chats(out);
    }

    /// Emits the chat list when it differs from the one last emitted.
    fn emit_chats(&mut self, out: &mut Vec<Effect>) {
        let views: Vec<ChatView> = self
            .chats
            .iter()
            .map(|chat| chat_view(chat, &self.names, &self.seen))
            .collect();
        if self.shown.as_ref() != Some(&views) {
            self.shown = Some(views.clone());
            out.push(Effect::Emit(Event::Chats(views)));
        }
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
        if let Contacts::Polling {
            next,
            give_up,
            waiting,
        } = &mut self.contacts
        {
            if now.mono >= *give_up {
                self.contacts = Contacts::GaveUp;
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
        self.lists_waiting += 1;
        self.next_refresh = Some(now.mono + self.timing.chats_refresh);
        out.push(request(
            "chats.list",
            Some(json!({"limit": CHATS_LIMIT})),
            Tag::ChatsList,
        ));
    }

    fn subscribe_params(&self) -> Value {
        let mut params = json!({"attachments": true, "include_reactions": true});
        // Left out until a row is known, which subscribes at the current tail.
        if let Some(rowid) = self.max_rowid {
            params["since_rowid"] = rowid.into();
        }
        params
    }

    /// Stops a link that answered the startup wrongly, then starts again as if it had dropped.
    fn restart(&mut self, now: Now, out: &mut Vec<Effect>) {
        out.push(Effect::StopLink);
        self.retry_later(now, out);
    }

    /// Starts a new link after `backoff_start`.
    fn retry_later(&mut self, now: Now, out: &mut Vec<Effect>) {
        self.link_gone();
        let wait = self.timing.backoff_start;
        self.phase = Phase::Retrying {
            at: now.mono + wait,
        };
        out.push(Effect::Emit(Event::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: wait,
        })));
    }

    fn fail(&mut self, reason: FailReason, out: &mut Vec<Effect>) {
        self.link_gone();
        self.phase = Phase::Failed;
        out.push(Effect::Emit(Event::Link(LinkState::Failed { reason })));
    }

    /// Drops what waited on the link: none of its answers can arrive any more, and a poll or
    /// refresh left due would go to the next link before its startup checks. An older page still
    /// loading would otherwise block `LoadOlder` until the chat is opened again.
    fn link_gone(&mut self) {
        if let Some(open) = &mut self.open {
            open.loading_older = false;
        }
        if matches!(self.contacts, Contacts::Polling { .. }) {
            self.contacts = Contacts::Unknown;
        }
        self.lists_waiting = 0;
        self.next_refresh = None;
        self.held.clear();
    }
}

impl Loaded {
    fn new(message: Message) -> Self {
        let sender = if message.is_from_me {
            None
        } else {
            named(message.sender_name.as_deref())
                .or(named(message.sender.as_deref()))
                .map(str::to_owned)
        };
        Self {
            id: message.id,
            guid: message.guid,
            created_at: message.created_at,
            from_me: message.is_from_me,
            sender,
            text: clean_text(message.text.as_deref()),
            unsent: message.unsent_at.is_some(),
            edited: message.edited_at.is_some(),
            reply_to: message.reply_to_guid,
            reactions: message.reactions.iter().map(ReactionEntry::new).collect(),
            attachments: message.attachments,
        }
    }

    /// The row as drawn; `loaded` is the whole chat, for finding what a reply answers.
    fn view(&self, loaded: &[Loaded]) -> MessageView {
        let body = if self.unsent {
            Body::Unsent
        } else if !self.text.is_empty() || !self.attachments.is_empty() {
            Body::Text(self.text.clone())
        } else {
            Body::Unsupported
        };
        let reply = self.reply_to.as_ref().map(|guid| {
            loaded
                .iter()
                .find(|m| &m.guid == guid)
                .map_or(ReplyView::Unknown, |target| {
                    ReplyView::Quote(target.text.chars().take(QUOTE_CHARS).collect())
                })
        });
        MessageView {
            key: MessageKey::Row(self.id),
            from_me: self.from_me,
            sender: self.sender.clone(),
            body,
            at: self.created_at,
            edited: self.edited,
            reply,
            reactions: fold_reactions(&self.reactions),
            attachments: self.attachments.iter().map(attachment_view).collect(),
            send_state: None,
        }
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
    /// Applies a reaction row to the message it answers, if that message is loaded. Adding one
    /// already there, or removing one that is not, changes nothing.
    fn react(&mut self, row: &Message) {
        let Some(target) = row.reacted_to_guid.as_deref().map(strip_part_prefix) else {
            return;
        };
        let Some(message) = self.messages.iter_mut().find(|m| m.guid == target) else {
            return;
        };
        let Some(kind) = reaction_kind(row.reaction_type.as_deref(), row.reaction_emoji.as_deref())
        else {
            return;
        };
        let entry = ReactionEntry {
            kind,
            reactor: reactor(row.is_from_me, row.sender.as_deref().unwrap_or_default()),
        };
        let at = message.reactions.iter().position(|known| *known == entry);
        match (row.is_reaction_add != Some(false), at) {
            (true, None) => message.reactions.push(entry),
            (false, Some(at)) => {
                message.reactions.remove(at);
            }
            _ => {}
        }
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

fn attachment_view(attachment: &Attachment) -> AttachmentView {
    let kind = if attachment.missing {
        AttachmentKind::Missing
    } else if attachment
        .mime_type
        .as_deref()
        .is_some_and(|mime| mime.starts_with("image/"))
    {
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
    }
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

/// A `messages.history` request for a page; `end` pages back from a message's time.
fn history_request(chat_id: i64, generation: u64, end: Option<Timestamp>) -> Effect {
    let mut params = json!({"chat_id": chat_id, "limit": HISTORY_LIMIT, "attachments": true});
    if let Some(end) = end {
        params["end"] = format!("{end:.3}").into();
    }
    request(
        "messages.history",
        Some(params),
        Tag::History {
            chat_id,
            older: end.is_some(),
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

fn chat_view(chat: &Chat, names: &HashMap<String, String>, seen: &SeenMap) -> ChatView {
    ChatView {
        id: chat.id,
        guid: chat.guid.clone(),
        title: chat_title(chat, names),
        last_message_at: chat.last_message_at,
        unread: chat.unread_count.is_some_and(|n| n > 0)
            && unseen(chat.last_message_at, seen.get(&chat.guid)),
        is_group: chat.is_group,
    }
}

/// Whether the chat's newest message is newer than the last time it was seen. A chat that was
/// never seen is unseen; one seen at some point with no known time since has nothing newer.
fn unseen(last_message_at: Option<Timestamp>, seen: Option<Timestamp>) -> bool {
    seen.is_none_or(|seen| last_message_at.is_some_and(|last| last > seen))
}

/// A chat's title: its own name, else its contact's name, else for a group its members' learned
/// names or handles, else its identifier.
pub(crate) fn chat_title(chat: &Chat, names: &HashMap<String, String>) -> String {
    if let Some(name) = named(chat.display_name.as_deref()).or(named(chat.contact_name.as_deref()))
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
    chat.identifier.clone()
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
    }

    impl Run {
        fn new() -> Self {
            let config = StateConfig {
                timing: Timing::default(),
                read_only: false,
                remote: false,
                seen: SeenMap::default(),
            };
            Self {
                state: State::new(config),
                t0: Instant::now(),
                at: Duration::ZERO,
            }
        }

        /// The tag of a history request for the chat open now.
        fn tag(&self, chat_id: i64, older: bool) -> Tag {
            let open = self.state.open.as_ref().map_or(0, |open| open.generation);
            history_tag(chat_id, older, open)
        }

        fn now(&self) -> Now {
            Now {
                mono: self.t0 + self.at,
                wall: Timestamp::UNIX_EPOCH.checked_add(self.at).unwrap(),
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
            let error = RpcError {
                code: -32603,
                message: "synthetic failure".to_owned(),
                data: None,
            };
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

    fn reconnecting() -> Effect {
        Effect::Emit(Event::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: secs(1),
        }))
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
        assert_eq!(tags(&effects), [Tag::Subscribe, Tag::ChatsList]);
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
        effects.extend(run.answer(Tag::ChatsList, chats()));
        effects.extend(run.ticks_until(secs(2)));
        effects.extend(run.answer(CONTACTS, ready()));
        effects.extend(run.answer(Tag::ChatsList, chats()));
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
        run.answer(Tag::ChatsList, chats());
        let early = run.tick_at(secs(1));
        assert!(early.is_empty(), "{early:?}");

        let poll = run.tick_at(secs(2));
        assert_eq!(requests(&poll), [("status", None)]);
        assert_eq!(tags(&poll), [CONTACTS]);

        let effects = run.answer(CONTACTS, ready());
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
        // Names are in, so polling stops.
        run.answer(Tag::ChatsList, chats());
        let later = run.ticks_until(secs(30));
        assert!(later.is_empty(), "{later:?}");
    }

    #[test]
    fn contacts_give_up_after_a_minute() {
        let mut run = Run::new();
        run.connect(pending());
        run.answer(Tag::ChatsList, chats());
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
        assert_eq!(notices, [Event::Notice(Notice::ContactsUnavailable)]);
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
        run.answer(Tag::ChatsList, chats());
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

        let effects = run.answer(Tag::ChatsList, list.clone());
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

        let again = run.answer(Tag::ChatsList, list.clone());
        assert!(events(&again).is_empty(), "{again:?}");

        // Reversed, the first entry is chat 4.
        list["chats"][0]["unread_count"] = json!(1);
        let changed = run.answer(Tag::ChatsList, list);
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
        let effects = run.answer(Tag::ChatsList, list);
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
    fn chats_refresh_every_minute() {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(Tag::ChatsList, chats());
        let early = run.ticks_until(secs(59));
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(
            requests(&run.tick_at(secs(60))),
            [("chats.list", Some(list_params()))]
        );
        // An unanswered list is not asked for again on top of itself.
        let waiting = run.ticks_until(secs(130));
        assert!(waiting.is_empty(), "{waiting:?}");
        run.answer(Tag::ChatsList, chats());
        assert_eq!(
            requests(&run.tick_at(secs(131))),
            [("chats.list", Some(list_params()))]
        );
    }

    #[test]
    fn link_end_starts_it_again_after_backoff_start() {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(Tag::ChatsList, chats());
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
    fn resubscribe_resumes_after_the_newest_row() {
        let mut run = Run::new();
        run.connect(ready());
        run.handle(ended());
        run.state.max_rowid = Some(9000);
        assert_eq!(run.ticks_until(secs(1)), [Effect::StartLink]);
        run.handle(Input::LinkStarted);
        let effects = run.answer(STARTUP, ready());
        assert_eq!(
            requests(&effects)[0],
            (
                "watch.subscribe",
                Some(json!({"attachments": true, "include_reactions": true, "since_rowid": 9000}))
            )
        );
    }

    #[test]
    fn link_end_stops_polling_and_refreshing() {
        let mut run = Run::new();
        run.connect(pending());
        run.at = Duration::from_millis(500);
        assert_eq!(run.handle(ended()), [reconnecting()]);
        // The poll due at 2 s and the refresh due at 60 s die with the link.
        assert_eq!(
            run.tick_at(Duration::from_millis(1500)),
            [Effect::StartLink]
        );
        let quiet = run.ticks_until(secs(90));
        assert!(quiet.is_empty(), "{quiet:?}");
    }

    #[test]
    fn imsg_not_found_is_fatal() {
        let mut run = Run::new();
        run.start();
        assert_eq!(
            run.handle(Input::SpawnFailed { not_found: true }),
            [Effect::Emit(Event::Link(LinkState::Failed {
                reason: FailReason::ImsgNotFound
            }))]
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
            [Effect::StopLink, reconnecting()]
        );
        assert_eq!(run.ticks_until(secs(2)), [Effect::StartLink]);
        // Nor when it comes after the next start.
        let late = run.handle(ended());
        assert!(late.is_empty(), "{late:?}");

        run.handle(Input::LinkStarted);
        run.answer(STARTUP, ready());
        assert_eq!(
            run.refuse(Tag::Subscribe),
            [Effect::StopLink, reconnecting()]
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
        assert_eq!(run.handle(busy), [Effect::StopLink, reconnecting()]);
    }

    #[test]
    fn a_list_not_sent_does_not_hold_up_the_refresh() {
        let mut run = Run::new();
        run.connect(ready());
        let effects = run.handle(not_sent(Tag::ChatsList));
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
        run.answer(Tag::ChatsList, chats());
        assert_eq!(tags(&run.ticks_until(secs(2))), [CONTACTS]);
        run.handle(not_sent(CONTACTS));
        assert_eq!(tags(&run.tick_at(secs(4))), [CONTACTS]);
    }

    #[test]
    fn a_chat_fetch_not_sent_drops_the_held_rows() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        let effects = run.handle(not_sent(Tag::ChatsGet(9)));
        assert!(effects.is_empty(), "{effects:?}");
        assert!(run.state.held.is_empty());
        let effects = run.handle(live(incoming(9, 401, "2026-12-09T13:01:00.000Z")));
        assert_eq!(tags(&effects), [Tag::ChatsGet(9)]);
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
        Tag::History {
            chat_id,
            older,
            open,
        }
    }

    fn open(chat_id: i64) -> Input {
        Input::Action(Action::OpenChat { chat_id })
    }

    /// Connects with the chat list answered, so chats 1 to 4 can be opened.
    fn ready_run() -> Run {
        let mut run = Run::new();
        run.connect(ready());
        run.answer(Tag::ChatsList, chats());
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
    fn open_chat_not_in_the_list_is_ignored() {
        let mut run = ready_run();
        let effects = run.handle(open(99));
        assert!(effects.is_empty(), "{effects:?}");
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
                    json!({"chat_id": 1, "limit": 50, "attachments": true, "end": "2027-01-15T09:40:00.000Z"})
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
        run.handle(open(1));

        // The older page of the first opening, and a first page of it, answer late.
        let stale_older = run.answer(history_tag(1, true, 1), page(52..102));
        assert!(stale_older.is_empty(), "{stale_older:?}");
        let stale_first = run.answer(history_tag(1, false, 1), page(100..110));
        assert!(stale_first.is_empty(), "{stale_first:?}");

        let view = conversation(&run.answer(run.tag(1, false), page(100..150))).unwrap();
        assert_eq!(ids(&view), (100..150).collect::<Vec<_>>());
        assert!(view.has_older, "the real first page was full");
        assert!(!view.loading_older);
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
                bytes: Some(2_048_000)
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
        run.answer(Tag::ChatsList, chats());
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
        let again = run.answer(Tag::ChatsList, chats());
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
        run.answer(Tag::ChatsList, chats());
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
        run.answer(Tag::ChatsList, chats());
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
        assert_eq!(run.state.max_rowid, Some(301));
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
        assert_eq!(run.state.max_rowid, Some(400));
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
        assert_eq!(run.state.max_rowid, Some(301));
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
        assert_eq!(run.state.max_rowid, Some(500));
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
        assert_eq!(run.state.max_rowid, Some(304));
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
        assert_eq!(run.state.max_rowid, Some(302));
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
        assert_eq!(tags(&effects), [Tag::ChatsGet(9)]);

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
        let list = chat_list(&run.answer(Tag::ChatsGet(9), reply)).expect("no chat list");
        assert_eq!(list_ids(&list), [9, 1, 2, 3, 4]);
        assert_eq!(
            list[0].last_message_at,
            Some(at_time("2026-12-09T13:02:00Z"))
        );
        assert!(list[0].unread, "one held row was incoming and unread");
        assert_eq!(list[0].title, "+15555550102, +15555550103");
    }

    #[test]
    fn held_unread_rows_are_counted() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        run.handle(live(incoming(9, 401, "2026-12-09T13:01:00.000Z")));
        let reply = json!({
            "id": 9, "identifier": "+15555550104", "guid": "G9", "is_group": false,
        });
        run.answer(Tag::ChatsGet(9), reply);
        let chat = run.state.chats.iter().find(|chat| chat.id == 9).unwrap();
        assert_eq!(chat.unread_count, Some(2));
    }

    #[test]
    fn failed_fetch_drops_the_held_rows() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        let effects = run.refuse(Tag::ChatsGet(9));
        assert!(chat_list(&effects).is_none());
        assert!(run.state.held.is_empty());
        // The next row for it asks again.
        let effects = run.handle(live(incoming(9, 401, "2026-12-09T13:01:00.000Z")));
        assert_eq!(tags(&effects), [Tag::ChatsGet(9)]);
    }

    #[test]
    fn fetched_chat_already_listed_is_not_inserted_twice() {
        let mut run = ready_run();
        run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        let listed = json!({"chats": [{"id": 9, "identifier": "x", "guid": "G9"}]});
        run.answer(Tag::ChatsList, listed);
        let reply = json!({"id": 9, "identifier": "x", "guid": "G9"});
        run.answer(Tag::ChatsGet(9), reply);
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
        run.answer(Tag::ChatsList, chats());

        let effects = run.handle(live(incoming(9, 400, "2026-12-09T13:00:00.000Z")));
        assert_eq!(requests(&effects), [("chats.list", Some(list_params()))]);
        // The list is already out for the first.
        let effects = run.handle(live(incoming(10, 401, "2026-12-09T13:01:00.000Z")));
        assert!(requests(&effects).is_empty(), "{effects:?}");

        // Its answer brings the chats, so nothing is held after it.
        run.answer(Tag::ChatsList, chats());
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
        let list = chat_list(&run.answer(Tag::ChatsList, chats())).expect("no chat list");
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
}
