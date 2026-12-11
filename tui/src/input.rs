//! Keys, clicks, the wheel and pastes, turned into changes to the window and actions for the
//! session.

use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use tapback_core::session::{
    Action, AttachmentKind, Body, LinkState, MessageKey, MessageView, PreviewState, SendState,
};

use crate::app::{App, Focus, PendingKey, Switcher, VimMode};
use crate::compose::Draft;

/// How many rows a turn of the wheel scrolls.
const WHEEL_ROWS: u16 = 3;

/// Which way a pane scrolls or a cursor steps, as the screen shows it: up is older messages and
/// chats higher in the list.
#[derive(Clone, Copy)]
enum Toward {
    Top,
    Bottom,
}

impl App {
    /// Takes in what the terminal reports, and returns what the session should do about it.
    pub fn on_input(&mut self, event: &Event) -> Vec<Action> {
        match event {
            // A terminal that reports releases and repeats reports the press too, and the press
            // is the keystroke.
            Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(*key),
            Event::Mouse(mouse) => self.on_mouse(*mouse),
            Event::Paste(text) => {
                self.paste(text);
                Vec::new()
            }
            Event::FocusLost => {
                self.set_terminal_focused(false);
                Vec::new()
            }
            Event::FocusGained => {
                self.set_terminal_focused(true);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// What the frame just drawn tells the session; called after every draw. A chat is seen when
    /// its newest message is on screen, and a first page shorter than the pane shows its oldest
    /// message without any scrolling, so both are read off the frame rather than the keys.
    pub fn after_draw(&mut self) -> Vec<Action> {
        let Some(conversation) = &self.conversation else {
            self.seen_newest = None;
            self.older_asked = None;
            return Vec::new();
        };
        let mut actions = Vec::new();
        // Each is asked once while its message stays on screen: every frame would otherwise
        // ask again. Leaving the screen forgets it, so scrolling away and back retries a load
        // that failed.
        let newest = conversation
            .messages
            .last()
            .map(|message| message.key)
            .filter(|_| self.areas.newest_on_screen);
        if newest.is_some() && newest != self.seen_newest {
            actions.push(Action::Seen {
                chat_id: conversation.chat_id,
            });
        }
        self.seen_newest = newest;
        let oldest = conversation
            .messages
            .first()
            .map(|message| message.key)
            .filter(|_| self.areas.oldest_on_screen);
        if oldest.is_none() {
            self.older_asked = None;
        } else if oldest != self.older_asked
            && conversation.has_older
            && !conversation.loading_older
        {
            actions.push(Action::LoadOlder);
            self.older_asked = oldest;
        }
        actions
    }

    fn on_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl {
            match key.code {
                KeyCode::Char('c') => {
                    self.quit = true;
                    return Vec::new();
                }
                KeyCode::Char('l') => {
                    self.retransmit_images();
                    self.clear_screen = true;
                    return Vec::new();
                }
                KeyCode::Char('k') => {
                    if self.switcher.is_some() {
                        self.switcher = None;
                    } else {
                        self.switcher = Some(Switcher::default());
                        self.clear_vim_pending();
                    }
                    return Vec::new();
                }
                _ => {}
            }
        }
        if self.switcher.is_some() {
            return self.switcher_key(key);
        }
        if ctrl {
            match key.code {
                KeyCode::Char('n') => return self.step_chat(Toward::Bottom),
                KeyCode::Char('p') => return self.step_chat(Toward::Top),
                _ => {}
            }
        }
        match (key.code, self.focus) {
            (KeyCode::Tab, _) => self.set_focus(self.focus.next()),
            (KeyCode::BackTab, _) => self.set_focus(self.focus.previous()),
            (KeyCode::PageUp, _) => {
                self.clear_vim_pending();
                self.scroll_messages(Toward::Top, self.page());
            }
            (KeyCode::PageDown, _) => {
                self.clear_vim_pending();
                self.scroll_messages(Toward::Bottom, self.page());
            }
            (_, Focus::Compose) => return self.compose_key(key),
            _ => return self.pane_key(key),
        }
        Vec::new()
    }

    fn pane_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.vim {
            if self.pending_key == Some(PendingKey::G) {
                self.pending_key = None;
                if plain(key) && key.code == KeyCode::Char('g') {
                    match self.focus {
                        Focus::List => {
                            self.chat_cursor = 0;
                            self.list_offset = 0;
                        }
                        Focus::Messages => self.jump_messages_top(),
                        Focus::Compose => {}
                    }
                }
                return Vec::new();
            }
            if ctrl {
                match (key.code, self.focus) {
                    (KeyCode::Char('d'), Focus::List) => {
                        self.scroll_list(Toward::Bottom, self.list_half_page());
                    }
                    (KeyCode::Char('u'), Focus::List) => {
                        self.scroll_list(Toward::Top, self.list_half_page());
                    }
                    (KeyCode::Char('d'), Focus::Messages) => {
                        self.scroll_messages(Toward::Bottom, self.messages_half_page());
                    }
                    (KeyCode::Char('u'), Focus::Messages) => {
                        self.scroll_messages(Toward::Top, self.messages_half_page());
                    }
                    _ => {}
                }
                return Vec::new();
            }
        }
        if !plain(key) {
            return Vec::new();
        }
        match (key.code, self.focus) {
            (KeyCode::Char('q'), _) => self.quit = true,
            (KeyCode::Char('r'), _) => return vec![Action::Reconnect],
            (KeyCode::Up | KeyCode::Char('k'), Focus::List) => {
                self.chat_cursor = self.chat_cursor.saturating_sub(1);
            }
            (KeyCode::Down | KeyCode::Char('j'), Focus::List) => {
                self.chat_cursor = (self.chat_cursor + 1).min(self.chats.len().saturating_sub(1));
            }
            (KeyCode::Enter, Focus::List) => return self.open_chat(self.chat_cursor),
            (KeyCode::Up | KeyCode::Char('k'), Focus::Messages) => {
                self.step_message_cursor(Toward::Top);
            }
            (KeyCode::Down | KeyCode::Char('j'), Focus::Messages) => {
                self.step_message_cursor(Toward::Bottom);
            }
            (KeyCode::Enter, Focus::Messages) => return self.open_attachment(0),
            (KeyCode::Char(digit @ '1'..='9'), Focus::Messages) => {
                // 1 opens the first.
                let index = (u32::from(digit) - u32::from('1')) as usize;
                return self.open_attachment(index);
            }
            (KeyCode::Char('e'), Focus::Messages) => self.copy_failed_send(),
            (KeyCode::Char('g'), Focus::List | Focus::Messages) if self.vim => {
                self.pending_key = Some(PendingKey::G);
            }
            (KeyCode::Char('G'), Focus::List) if self.vim => {
                self.chat_cursor = self.chats.len().saturating_sub(1);
            }
            (KeyCode::Char('G'), Focus::Messages) if self.vim => {
                self.jump_messages_bottom();
            }
            (KeyCode::Char('l'), Focus::List) if self.vim => {
                self.set_focus(Focus::Messages);
            }
            (KeyCode::Char('h'), Focus::Messages) if self.vim => {
                self.set_focus(Focus::List);
            }
            (KeyCode::Char('i' | 'a'), Focus::List | Focus::Messages)
                if self.vim && self.compose_chat().is_some() =>
            {
                self.enter_compose_insert();
            }
            _ => {}
        }
        Vec::new()
    }

    fn switcher_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.switcher = None,
            KeyCode::Enter => {
                let selected = self.switcher.as_ref().and_then(|switcher| {
                    self.switcher_matches()
                        .get(switcher.cursor)
                        .map(|&(index, _)| index)
                });
                if let Some(index) = selected {
                    self.switcher = None;
                    return self.open_chat(index);
                }
            }
            KeyCode::Up => {
                if let Some(switcher) = &mut self.switcher {
                    switcher.cursor = switcher.cursor.saturating_sub(1);
                }
            }
            KeyCode::Char('p') if ctrl => {
                if let Some(switcher) = &mut self.switcher {
                    switcher.cursor = switcher.cursor.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                let last = self.switcher_matches().len().saturating_sub(1);
                if let Some(switcher) = &mut self.switcher {
                    switcher.cursor = (switcher.cursor + 1).min(last);
                }
            }
            KeyCode::Char('n') if ctrl => {
                let last = self.switcher_matches().len().saturating_sub(1);
                if let Some(switcher) = &mut self.switcher {
                    switcher.cursor = (switcher.cursor + 1).min(last);
                }
            }
            KeyCode::Backspace => {
                if let Some(switcher) = &mut self.switcher
                    && switcher.query.pop().is_some()
                {
                    switcher.cursor = 0;
                    switcher.offset = 0;
                }
            }
            KeyCode::Char(c) if plain(key) => {
                if let Some(switcher) = &mut self.switcher {
                    switcher.query.push(c);
                    switcher.cursor = 0;
                    switcher.offset = 0;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn compose_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if self.vim && self.vim_mode == VimMode::Normal {
            return self.compose_normal_key(key);
        }
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc {
            if self.vim {
                self.vim_mode = VimMode::Normal;
                self.clear_vim_pending();
                self.insert_undo_saved = false;
                if let Some(draft) = self.compose_draft() {
                    draft.clamp_normal();
                }
            } else {
                self.set_focus(Focus::Messages);
            }
        } else if key.code == KeyCode::Enter && !alt {
            self.clear_vim_pending();
            self.insert_undo_saved = false;
            return self.send();
        } else if self.compose_chat().is_some() {
            let track_undo = self.vim && !self.insert_undo_saved;
            let mut saved = false;
            if let Some(draft) = self.compose_draft() {
                let mutates = match key.code {
                    KeyCode::Enter => true,
                    KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => true,
                    KeyCode::Char(_) if plain(key) => true,
                    KeyCode::Backspace => draft.cursor() > 0,
                    KeyCode::Delete => draft.cursor() < draft.text().len(),
                    _ => false,
                };
                if track_undo && mutates {
                    draft.save_undo();
                    saved = true;
                }
                match key.code {
                    KeyCode::Enter => draft.insert("\n"),
                    // Ctrl-J reaches the window the same in every terminal, while Alt-Enter can
                    // arrive as a plain Enter, which sends: a Mac terminal sends Option-Enter as
                    // Enter unless its Option key is set to act as Meta.
                    KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        draft.insert("\n");
                    }
                    KeyCode::Char(c) if plain(key) => draft.insert(c.encode_utf8(&mut [0; 4])),
                    KeyCode::Backspace => draft.backspace(),
                    KeyCode::Delete => draft.delete(),
                    KeyCode::Left => draft.left(),
                    KeyCode::Right => draft.right(),
                    KeyCode::Home => draft.home(),
                    KeyCode::End => draft.end(),
                    _ => {}
                }
            }
            if saved {
                self.insert_undo_saved = true;
            }
        }
        Vec::new()
    }

    fn compose_normal_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if let Some(pending) = self.pending_key.take() {
            self.vim_desired_col = None;
            if plain(key)
                && let KeyCode::Char(c) = key.code
            {
                self.apply_compose_pending(pending, c);
            }
            return Vec::new();
        }
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc {
            self.set_focus(Focus::Messages);
            return Vec::new();
        }
        if key.code == KeyCode::Enter && !alt {
            self.clear_vim_pending();
            self.insert_undo_saved = false;
            return self.send();
        }
        if !plain(key) || self.compose_chat().is_none() {
            return Vec::new();
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let col = self.vim_desired_col;
                if let Some(draft) = self.compose_draft() {
                    let target = col.unwrap_or_else(|| draft.line_char_col());
                    draft.vim_down(Some(target));
                    self.vim_desired_col = Some(target);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let col = self.vim_desired_col;
                if let Some(draft) = self.compose_draft() {
                    let target = col.unwrap_or_else(|| draft.line_char_col());
                    draft.vim_up(Some(target));
                    self.vim_desired_col = Some(target);
                }
            }
            KeyCode::Char('d') => {
                self.pending_key = Some(PendingKey::D);
                self.vim_desired_col = None;
            }
            KeyCode::Char('c') => {
                self.pending_key = Some(PendingKey::C);
                self.vim_desired_col = None;
            }
            KeyCode::Char('r') => {
                self.pending_key = Some(PendingKey::R);
                self.vim_desired_col = None;
            }
            KeyCode::Char('g') => {
                self.pending_key = Some(PendingKey::G);
                self.vim_desired_col = None;
            }
            _ => {
                self.vim_desired_col = None;
                self.apply_compose_normal_key(key.code);
            }
        }
        Vec::new()
    }

    fn apply_compose_pending(&mut self, pending: PendingKey, c: char) {
        let Some(draft) = self.compose_draft() else {
            return;
        };
        match (pending, c) {
            (PendingKey::D, 'd') => draft.vim_delete_line(),
            (PendingKey::D, 'w') => draft.vim_delete_word(),
            (PendingKey::C, 'c') => {
                let saved = draft.vim_change_line();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = saved;
            }
            (PendingKey::C, 'w') => {
                let saved = draft.vim_change_word();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = saved;
            }
            (PendingKey::R, ch) => draft.vim_replace_char(ch),
            (PendingKey::G, 'g') => draft.vim_top(),
            _ => {}
        }
    }

    fn apply_compose_normal_key(&mut self, code: KeyCode) {
        let Some(draft) = self.compose_draft() else {
            return;
        };
        match code {
            KeyCode::Char('h') | KeyCode::Left => draft.vim_left(),
            KeyCode::Char('l') | KeyCode::Right => draft.vim_right(),
            KeyCode::Char('w') => draft.vim_word_forward(),
            KeyCode::Char('b') => draft.vim_word_backward(),
            KeyCode::Char('e') => draft.vim_word_end(),
            KeyCode::Char('0') | KeyCode::Home => draft.home(),
            KeyCode::Char('^') => draft.vim_first_non_blank(),
            KeyCode::Char('$') | KeyCode::End => draft.vim_line_end(),
            KeyCode::Char('G') => draft.vim_last_line(),
            KeyCode::Char('i') => {
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = false;
            }
            KeyCode::Char('a') => {
                draft.vim_append();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = false;
            }
            KeyCode::Char('I') => {
                draft.vim_insert_line_start();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = false;
            }
            KeyCode::Char('A') => {
                draft.end();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = false;
            }
            KeyCode::Char('o') => {
                draft.vim_open_below();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = true;
            }
            KeyCode::Char('O') => {
                draft.vim_open_above();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = true;
            }
            KeyCode::Char('x') | KeyCode::Delete => draft.vim_delete_char(),
            KeyCode::Char('D') => draft.vim_delete_to_end(),
            KeyCode::Char('C') => {
                let saved = draft.vim_change_to_end();
                self.vim_mode = VimMode::Insert;
                self.insert_undo_saved = saved;
            }
            KeyCode::Char('u') => {
                draft.undo();
            }
            _ => {}
        }
    }

    fn set_focus(&mut self, focus: Focus) {
        if self.focus != focus {
            self.focus = focus;
            if focus == Focus::Compose {
                self.vim_mode = VimMode::Insert;
            }
            self.clear_vim_pending();
            self.insert_undo_saved = false;
        }
    }

    fn enter_compose_insert(&mut self) {
        self.focus = Focus::Compose;
        self.vim_mode = VimMode::Insert;
        self.clear_vim_pending();
        self.insert_undo_saved = false;
    }

    /// The chat whose draft the compose line edits and sends: the chat last opened, even while
    /// its messages are on their way, so that nothing typed in that wait lands in the chat still
    /// shown. `None` while the line is disabled (no chat opened, read-only, or the session cannot
    /// send): render shows a hint in place of the draft then, and an edit would change text the
    /// user cannot see.
    fn compose_chat(&self) -> Option<i64> {
        let chat_id = self.opened?;
        // `can_send` is the session's, the same for every chat, so the view still shown answers
        // for the chat on its way; before the first view, the link does.
        let can_send = self
            .conversation
            .as_ref()
            .map_or(self.link == LinkState::Connected, |conversation| {
                conversation.can_send
            });
        (can_send && !self.read_only).then_some(chat_id)
    }

    /// The compose line's draft, made when first wanted.
    fn compose_draft(&mut self) -> Option<&mut Draft> {
        let chat_id = self.compose_chat()?;
        Some(self.drafts.entry(chat_id).or_default())
    }

    /// Sends the compose line's draft as typed, unless it is blank or the line is disabled.
    fn send(&mut self) -> Vec<Action> {
        // The session sends to the chat it has open. The opened chat's messages showing is the
        // sign that it has: one that had left the session's list is never opened, and the chat
        // before it stays open.
        let shown = self
            .conversation
            .as_ref()
            .map(|conversation| conversation.chat_id);
        let Some(draft) = self
            .compose_chat()
            .filter(|&chat_id| Some(chat_id) == shown)
            .and_then(|chat_id| self.drafts.get_mut(&chat_id))
            .filter(|draft| !draft.text().trim().is_empty())
        else {
            return Vec::new();
        };
        let text = draft.take();
        // The message shows at once at the bottom, as sending.
        self.scroll_from_bottom = 0;
        self.scroll_anchor = None;
        vec![Action::SendText { text }]
    }

    fn paste(&mut self, text: &str) {
        if let Some(switcher) = &mut self.switcher {
            if !text.is_empty() {
                let single = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
                switcher.query.push_str(&single);
                switcher.cursor = 0;
                switcher.offset = 0;
            }
            return;
        }
        if text.is_empty() {
            return;
        }
        let save_undo = self.vim && !self.insert_undo_saved;
        let Some(draft) = self.compose_draft() else {
            return;
        };
        if save_undo {
            draft.save_undo();
        }
        // Terminals differ in what a pasted line break is: CR LF, a bare CR, or LF.
        draft.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
        self.focus = Focus::Compose;
        self.vim_mode = VimMode::Insert;
        self.clear_vim_pending();
        self.insert_undo_saved = self.vim;
    }

    fn open_chat(&mut self, index: usize) -> Vec<Action> {
        let Some(chat_id) = self.chats.get(index).map(|chat| chat.id) else {
            return Vec::new();
        };
        self.chat_cursor = index;
        self.opened = Some(chat_id);
        // Whether the chat can send comes only with its messages, so the link and the read-only
        // flag decide now. A chat that cannot take a message opens for reading.
        if !self.read_only && self.link == LinkState::Connected {
            self.enter_compose_insert();
        } else {
            self.focus = Focus::Messages;
            self.clear_vim_pending();
            self.insert_undo_saved = false;
        }
        vec![Action::OpenChat { chat_id }]
    }

    /// Steps to the next or previous chat relative to the currently opened chat (or `chat_cursor`
    /// when none is open), clamping at the ends of `self.chats`.
    fn step_chat(&mut self, toward: Toward) -> Vec<Action> {
        self.clear_vim_pending();
        let Some(last) = self.chats.len().checked_sub(1) else {
            return Vec::new();
        };
        let current = self
            .opened
            .and_then(|id| self.chats.iter().position(|chat| chat.id == id))
            .unwrap_or(self.chat_cursor.min(last));
        let target = match toward {
            Toward::Top => current.saturating_sub(1),
            Toward::Bottom => (current + 1).min(last),
        };
        if self.opened == Some(self.chats[target].id) {
            self.chat_cursor = target;
            return Vec::new();
        }
        self.open_chat(target)
    }

    fn jump_messages_top(&mut self) {
        let Some(conversation) = &self.conversation else {
            return;
        };
        if conversation.messages.is_empty() {
            return;
        }
        self.message_cursor = Some(0);
        self.scroll_from_bottom = u16::MAX;
        self.reveal_cursor = true;
        self.scroll_anchor = None;
    }

    fn jump_messages_bottom(&mut self) {
        let Some(last) = self
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.messages.len().checked_sub(1))
        else {
            return;
        };
        self.message_cursor = Some(last);
        self.scroll_from_bottom = 0;
        self.reveal_cursor = true;
        self.scroll_anchor = None;
    }

    fn step_message_cursor(&mut self, toward: Toward) {
        let Some(last) = self
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.messages.len().checked_sub(1))
        else {
            return;
        };
        self.message_cursor = Some(match (self.message_cursor, toward) {
            // The first press picks the newest message on screen, so the view stays where the
            // wheel left it.
            (None, _) => self
                .areas
                .message_rows
                .last()
                .map_or(last, |&(_, index)| index.min(last)),
            (Some(cursor), Toward::Top) => cursor.saturating_sub(1),
            (Some(cursor), Toward::Bottom) => (cursor + 1).min(last),
        });
        self.reveal_cursor = true;
        self.scroll_anchor = None;
    }

    fn selected(&self) -> Option<&MessageView> {
        self.conversation
            .as_ref()?
            .messages
            .get(self.message_cursor?)
    }

    /// Chooses whether activating attachment `index` on `message_id` fetches an inline preview or
    /// opens the original attachment in the external viewer.
    #[must_use]
    pub fn activate_attachment(&self, message_id: i64, index: usize) -> Vec<Action> {
        let attachment = self
            .conversation
            .as_ref()
            .and_then(|conversation| {
                conversation
                    .messages
                    .iter()
                    .find(|message| message.key == MessageKey::Row(message_id))
            })
            .and_then(|message| message.attachments.get(index));
        let action = match attachment {
            Some(att)
                if self.images_enabled()
                    && att.kind == AttachmentKind::Photo
                    && !self
                        .images
                        .as_ref()
                        .is_some_and(|images| images.failed((message_id, index)))
                    && matches!(att.preview, PreviewState::None | PreviewState::Loading) =>
            {
                Action::LoadPreview { message_id, index }
            }
            _ => Action::OpenAttachment { message_id, index },
        };
        vec![action]
    }

    fn open_attachment(&self, index: usize) -> Vec<Action> {
        match self.selected() {
            // Only a row imsg stored has attachments; a send still on its way has none.
            Some(MessageView {
                key: MessageKey::Row(message_id),
                attachments,
                ..
            }) if index < attachments.len() => self.activate_attachment(*message_id, index),
            _ => Vec::new(),
        }
    }

    /// Puts the text of a send that failed, or may have, in the draft: in place of a blank one, and
    /// on a new line after any text typed, which it must not wipe. Only a fresh Enter sends it
    /// again: a send that may have gone out must never go twice on its own.
    fn copy_failed_send(&mut self) {
        let Some(conversation) = &self.conversation else {
            return;
        };
        // The message is the shown chat's, so it goes only into that chat's draft, and only while
        // the line shows it.
        if self.compose_chat() != Some(conversation.chat_id) {
            return;
        }
        let Some(MessageView {
            body: Body::Text(text),
            send_state: Some(SendState::NotSent | SendState::MaybeSent),
            ..
        }) = self
            .message_cursor
            .and_then(|cursor| conversation.messages.get(cursor))
        else {
            return;
        };
        let typed = self
            .drafts
            .get(&conversation.chat_id)
            .map_or("", Draft::text);
        let copy = if typed.trim().is_empty() {
            text.clone()
        } else {
            format!("{typed}\n{text}")
        };
        let mut draft = Draft::default();
        draft.insert(&copy);
        self.drafts.insert(conversation.chat_id, draft);
        self.enter_compose_insert();
    }

    /// A page of the conversation: the pane inside its border, less a row kept in view from the
    /// page before.
    fn page(&self) -> u16 {
        self.areas.messages.height.saturating_sub(3).max(1)
    }

    fn messages_half_page(&self) -> u16 {
        (self.areas.messages.height.saturating_sub(2) / 2).max(1)
    }

    fn list_half_page(&self) -> usize {
        (usize::from(self.areas.list.height.saturating_sub(2)) / 2).max(1)
    }

    fn scroll_messages(&mut self, toward: Toward, rows: u16) {
        self.scroll_anchor = None;
        // Drawing clamps the scroll to the conversation's height.
        self.scroll_from_bottom = match toward {
            Toward::Top => self.scroll_from_bottom.saturating_add(rows),
            Toward::Bottom => self.scroll_from_bottom.saturating_sub(rows),
        };
    }

    fn scroll_list(&mut self, toward: Toward, rows: usize) {
        // The list keeps its cursor on screen, so the cursor moves with the rows under it.
        let last = self.chats.len().saturating_sub(1);
        let last_offset = self.chats.len().saturating_sub(self.areas.chat_rows.len());
        (self.list_offset, self.chat_cursor) = match toward {
            Toward::Top => (
                self.list_offset.saturating_sub(rows),
                self.chat_cursor.saturating_sub(rows),
            ),
            Toward::Bottom => (
                (self.list_offset + rows).min(last_offset),
                (self.chat_cursor + rows).min(last),
            ),
        };
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> Vec<Action> {
        let at = Position::new(mouse.column, mouse.row);
        if self.switcher.is_some() {
            return self.switcher_mouse(mouse.kind, at);
        }
        // `acts_on` lets only these kinds reach the window.
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.clear_vim_pending();
                return self.click(at);
            }
            MouseEventKind::ScrollUp => {
                self.clear_vim_pending();
                self.wheel(at, Toward::Top);
            }
            MouseEventKind::ScrollDown => {
                self.clear_vim_pending();
                self.wheel(at, Toward::Bottom);
            }
            _ => {}
        }
        Vec::new()
    }

    fn switcher_mouse(&mut self, kind: MouseEventKind, at: Position) -> Vec<Action> {
        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(&(_, chat_id)) = self
                    .areas
                    .switcher_rows
                    .iter()
                    .find(|(rect, _)| rect.contains(at))
                {
                    self.switcher = None;
                    let index = self.chats.iter().position(|chat| chat.id == chat_id);
                    return index.map_or_else(Vec::new, |index| self.open_chat(index));
                }
                if !self.areas.switcher.is_some_and(|rect| rect.contains(at)) {
                    self.switcher = None;
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(switcher) = &mut self.switcher {
                    switcher.cursor = switcher.cursor.saturating_sub(1);
                }
            }
            MouseEventKind::ScrollDown => {
                let last = self.switcher_matches().len().saturating_sub(1);
                if let Some(switcher) = &mut self.switcher {
                    switcher.cursor = (switcher.cursor + 1).min(last);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn wheel(&mut self, at: Position, toward: Toward) {
        if self.areas.list.contains(at) {
            self.scroll_list(toward, usize::from(WHEEL_ROWS));
        } else if self.areas.messages.contains(at) {
            self.scroll_messages(toward, WHEEL_ROWS);
        }
    }

    fn click(&mut self, at: Position) -> Vec<Action> {
        let hit = |rect: &Rect| rect.contains(at);
        if let Some(&(_, chat_id)) = self.areas.chat_rows.iter().find(|(rect, _)| hit(rect)) {
            let index = self.chats.iter().position(|chat| chat.id == chat_id);
            return index.map_or_else(Vec::new, |index| self.open_chat(index));
        }
        if hit(&self.areas.compose) {
            self.enter_compose_insert();
            return Vec::new();
        }
        if let Some(&(_, index)) = self.areas.message_rows.iter().find(|(rect, _)| hit(rect)) {
            // What was clicked is on screen already: revealing it could move the view under the
            // pointer.
            self.message_cursor = Some(index);
            self.set_focus(Focus::Messages);
        }
        if let Some(&(_, message_id, index)) = self.areas.photos.iter().find(|(rect, ..)| hit(rect))
        {
            return vec![Action::OpenAttachment { message_id, index }];
        }
        self.areas
            .placeholders
            .iter()
            .find(|(rect, ..)| hit(rect))
            .map_or_else(Vec::new, |&(_, message_id, index)| {
                self.activate_attachment(message_id, index)
            })
    }
}

impl Focus {
    /// The pane Tab moves to.
    fn next(self) -> Focus {
        match self {
            Focus::List => Focus::Messages,
            Focus::Messages => Focus::Compose,
            Focus::Compose => Focus::List,
        }
    }

    /// The pane Shift-Tab moves to.
    fn previous(self) -> Focus {
        match self {
            Focus::List => Focus::Compose,
            Focus::Messages => Focus::List,
            Focus::Compose => Focus::Messages,
        }
    }
}

/// Neither Ctrl nor Alt is held: the key is a letter to type or a plain command.
fn plain(key: KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Whether the window acts on `event`, as far as the mouse goes: of its reports only those
/// `on_mouse` answers pass, since with the mouse captured the terminal reports every move of the
/// pointer, and each report would wake the loop to lay out and draw the same frame again. Every
/// other event passes.
#[must_use]
pub fn acts_on(event: &Event) -> bool {
    match event {
        Event::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
        ),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;
    use std::path::PathBuf;
    use std::time::Duration;

    use ratatui::crossterm::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    };
    use ratatui::layout::Rect;
    use tapback_core::session::{
        Action, AttachmentKind, AttachmentView, ConversationView, Event as SessionEvent,
        FailReason, LinkState, MessageKey, MessageView, PreviewState, SendState,
    };

    use super::acts_on;
    use crate::app::{App, Focus, PendingKey, VimMode};
    use crate::compose::Draft;
    use crate::test_support::{
        app, app_with_images, chat, conversation, draw, finish_decodes, finish_jobs, message, mine,
        photo, screen,
    };

    fn key(code: KeyCode) -> Event {
        with(code, KeyModifiers::NONE)
    }

    fn with(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn press(app: &mut App, code: KeyCode) -> Vec<Action> {
        app.on_input(&key(code))
    }

    fn presses(app: &mut App, code: KeyCode, times: usize) {
        for _ in 0..times {
            assert_eq!(press(app, code), [], "{code:?}");
        }
    }

    fn typed(app: &mut App, text: &str) -> Vec<Action> {
        text.chars()
            .flat_map(|c| press(app, KeyCode::Char(c)))
            .collect()
    }

    fn paste(app: &mut App, text: &str) -> Vec<Action> {
        app.on_input(&Event::Paste(text.to_owned()))
    }

    /// A mouse event on the top-left cell of `at`.
    fn mouse(kind: MouseEventKind, at: Rect) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: at.x,
            row: at.y,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn click(at: Rect) -> Event {
        mouse(MouseEventKind::Down(MouseButton::Left), at)
    }

    fn draft(app: &App, chat_id: i64) -> &str {
        app.drafts.get(&chat_id).map_or("", Draft::text)
    }

    /// A window on a connected link, with three chats listed and none open.
    fn connected() -> App {
        let mut app = app();
        app.on_session(SessionEvent::Link(LinkState::Connected));
        let chats = vec![
            chat(1, "Avery Example"),
            chat(2, "Book Club"),
            chat(3, "Casey Example"),
        ];
        app.on_session(SessionEvent::Chats(chats));
        app
    }

    /// Messages `ids`, a line each.
    fn lines(ids: RangeInclusive<i64>) -> Vec<MessageView> {
        ids.map(|id| message(id, &format!("message {id}")))
            .collect()
    }

    /// Opens `view`'s chat from the list as the user does, then gives the window its messages.
    fn open_view(app: &mut App, view: ConversationView) {
        let chat_id = view.chat_id;
        app.focus = Focus::List;
        app.chat_cursor = app
            .chats
            .iter()
            .position(|chat| chat.id == chat_id)
            .expect("the chat is listed");
        assert_eq!(press(app, KeyCode::Enter), [Action::OpenChat { chat_id }]);
        app.on_session(SessionEvent::Conversation(Some(view)));
    }

    fn open(app: &mut App, chat_id: i64, messages: Vec<MessageView>) {
        open_view(app, conversation(chat_id, messages));
    }

    #[test]
    fn tab_cycles_focus_both_ways() {
        let mut app = connected();
        for focus in [Focus::Messages, Focus::Compose, Focus::List] {
            assert_eq!(press(&mut app, KeyCode::Tab), []);
            assert_eq!(app.focus, focus);
        }
        for focus in [Focus::Compose, Focus::Messages, Focus::List] {
            assert_eq!(press(&mut app, KeyCode::BackTab), []);
            assert_eq!(app.focus, focus);
        }
    }

    #[test]
    fn arrows_and_jk_move_in_the_list() {
        let mut app = connected();
        for (code, cursor) in [
            (KeyCode::Down, 1),
            (KeyCode::Char('j'), 2),
            (KeyCode::Down, 2),
            (KeyCode::Up, 1),
            (KeyCode::Char('k'), 0),
            (KeyCode::Up, 0),
        ] {
            assert_eq!(press(&mut app, code), []);
            assert_eq!(app.chat_cursor, cursor, "{code:?}");
        }
        let mut empty = App::new(false, true);
        press(&mut empty, KeyCode::Down);
        assert_eq!(empty.chat_cursor, 0);
    }

    #[test]
    fn enter_on_a_chat_opens_it_and_focuses_compose_only_when_it_can_send() {
        let reconnecting = LinkState::Reconnecting {
            attempt: 1,
            retry_in: Duration::from_secs(1),
        };
        for (link, read_only, focus) in [
            (LinkState::Connected, false, Focus::Compose),
            (LinkState::Connected, true, Focus::Messages),
            (LinkState::Connecting, false, Focus::Messages),
            (reconnecting, false, Focus::Messages),
        ] {
            let mut app = connected();
            app.read_only = read_only;
            app.on_session(SessionEvent::Link(link.clone()));
            press(&mut app, KeyCode::Down);
            assert_eq!(
                press(&mut app, KeyCode::Enter),
                [Action::OpenChat { chat_id: 2 }]
            );
            assert_eq!(app.focus, focus, "{link:?}, read-only {read_only}");
        }
        let mut empty = App::new(false, true);
        assert_eq!(press(&mut empty, KeyCode::Enter), []);
        assert_eq!(empty.focus, Focus::List);
    }

    #[test]
    fn r_reconnects_outside_compose_in_every_link_state() {
        let failed = LinkState::Failed {
            reason: FailReason::ImsgNotFound,
        };
        let reconnecting = LinkState::Reconnecting {
            attempt: 3,
            retry_in: Duration::from_secs(8),
        };
        for link in [
            LinkState::Connecting,
            LinkState::Connected,
            reconnecting,
            failed,
        ] {
            let mut app = connected();
            app.on_session(SessionEvent::Link(link.clone()));
            for focus in [Focus::List, Focus::Messages] {
                app.focus = focus;
                assert_eq!(
                    press(&mut app, KeyCode::Char('r')),
                    [Action::Reconnect],
                    "{link:?} {focus:?}"
                );
            }
        }
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        assert_eq!(typed(&mut app, "r"), []);
        assert_eq!(draft(&app, 1), "r");
        // Held with Ctrl or Alt, the letters outside the compose line do nothing.
        app.focus = Focus::List;
        assert_eq!(
            app.on_input(&with(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            []
        );
        assert_eq!(
            app.on_input(&with(KeyCode::Char('q'), KeyModifiers::ALT)),
            []
        );
        assert!(!app.should_quit());
    }

    #[test]
    fn q_types_in_compose_and_quits_elsewhere() {
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(typed(&mut app, "q"), []);
        assert_eq!(draft(&app, 1), "q");
        assert!(!app.should_quit());
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert_eq!(app.focus, Focus::Messages);
        assert_eq!(press(&mut app, KeyCode::Char('q')), []);
        assert!(app.should_quit());
        let mut app = connected();
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit());
    }

    #[test]
    fn ctrl_c_quits_from_compose() {
        for focus in [Focus::Compose, Focus::List, Focus::Messages] {
            let mut app = connected();
            open(&mut app, 1, Vec::new());
            typed(&mut app, "hi");
            app.focus = focus;
            let ctrl_c = with(KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert_eq!(app.on_input(&ctrl_c), []);
            assert!(app.should_quit(), "{focus:?}");
            assert_eq!(draft(&app, 1), "hi");
        }
    }

    #[test]
    fn enter_sends_and_clears() {
        let mut app = connected();
        open(&mut app, 2, lines(1..=30));
        app.drafts
            .insert(1, Draft::with_text("for another chat", 0));
        typed(&mut app, " see you at noon ");
        app.scroll_from_bottom = 10;
        // Sent as typed: only the check for a blank draft trims.
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: " see you at noon ".to_owned()
            }]
        );
        assert_eq!(app.drafts[&2], Draft::default());
        assert_eq!(draft(&app, 1), "for another chat");
        // The sent message shows at the bottom.
        assert_eq!(app.scroll_from_bottom, 0);
        assert_eq!(app.focus, Focus::Compose);
    }

    #[test]
    fn blank_enter_sends_nothing() {
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        typed(&mut app, "  ");
        app.on_input(&with(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert_eq!(draft(&app, 1), "  \n");
    }

    #[test]
    fn alt_enter_and_ctrl_j_insert_a_newline() {
        for newline in [
            with(KeyCode::Enter, KeyModifiers::ALT),
            // Ctrl-J as raw mode reads it.
            with(KeyCode::Char('j'), KeyModifiers::CONTROL),
        ] {
            let mut app = connected();
            open(&mut app, 1, Vec::new());
            typed(&mut app, "first");
            assert_eq!(app.on_input(&newline), [], "{newline:?}");
            typed(&mut app, "second");
            assert_eq!(draft(&app, 1), "first\nsecond", "{newline:?}");
        }
    }

    #[test]
    fn a_compose_line_that_cannot_send_takes_no_text() {
        let mut app = connected();
        let mut failed = mine(5, "running late");
        failed.send_state = Some(SendState::NotSent);
        let mut view = conversation(1, vec![failed]);
        open_view(&mut app, view.clone());
        typed(&mut app, "kept");
        // The link drops: the box shows a hint in place of the draft, which stays as it was.
        view.can_send = false;
        app.on_session(SessionEvent::Conversation(Some(view.clone())));
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(typed(&mut app, "lost q"), []);
        for event in [
            key(KeyCode::Backspace),
            key(KeyCode::Enter),
            with(KeyCode::Enter, KeyModifiers::ALT),
            with(KeyCode::Char('j'), KeyModifiers::CONTROL),
            Event::Paste("pasted".to_owned()),
        ] {
            assert_eq!(app.on_input(&event), [], "{event:?}");
        }
        assert!(!app.should_quit());
        app.focus = Focus::Messages;
        app.message_cursor = Some(0);
        assert_eq!(press(&mut app, KeyCode::Char('e')), []);
        assert_eq!((draft(&app, 1), app.focus), ("kept", Focus::Messages));
        // Tab and Esc still move the focus.
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Compose);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Messages);
        // Back on line, the draft takes text again.
        view.can_send = true;
        app.on_session(SessionEvent::Conversation(Some(view)));
        app.focus = Focus::Compose;
        typed(&mut app, "!");
        assert_eq!(draft(&app, 1), "kept!");
    }

    #[test]
    fn typing_while_a_chat_opens_goes_to_that_chat() {
        let mut app = connected();
        let mut failed = mine(11, "running late");
        failed.send_state = Some(SendState::NotSent);
        open(&mut app, 1, vec![message(10, "hello"), failed]);
        typed(&mut app, "for one");
        app.focus = Focus::List;
        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChat { chat_id: 2 }]
        );
        // Chat 1 shows until chat 2's messages come; what is typed meanwhile is chat 2's.
        assert_eq!(app.focus, Focus::Compose);
        typed(&mut app, "for ");
        paste(&mut app, "two");
        // Enter waits for chat 2 to show, the sign that the session has it open.
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        // A failed send of chat 1's is not copied into chat 2's draft.
        app.focus = Focus::Messages;
        app.message_cursor = Some(1);
        assert_eq!(press(&mut app, KeyCode::Char('e')), []);
        assert_eq!((draft(&app, 1), draft(&app, 2)), ("for one", "for two"));
        app.on_session(SessionEvent::Conversation(Some(conversation(
            2,
            Vec::new(),
        ))));
        let terminal = draw(&mut app, 80, 20);
        let whole = screen(&terminal).join("\n");
        assert!(whole.contains("for two"), "{whole}");
        app.focus = Focus::Compose;
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "for two".to_owned()
            }]
        );
        assert_eq!(draft(&app, 1), "for one");
    }

    #[test]
    fn what_is_typed_before_the_first_chat_shows_waits_in_its_draft() {
        let mut app = connected();
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChat { chat_id: 1 }]
        );
        assert_eq!(typed(&mut app, "hi"), []);
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            Vec::new(),
        ))));
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "hi".to_owned()
            }]
        );
        // With the link down, the line takes nothing before the first view either.
        let mut app = connected();
        app.on_session(SessionEvent::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: Duration::from_secs(1),
        }));
        press(&mut app, KeyCode::Enter);
        app.focus = Focus::Compose;
        assert_eq!(typed(&mut app, "hi"), []);
        assert!(app.drafts.is_empty());
    }

    #[test]
    fn read_only_never_emits_send() {
        let mut app = connected();
        app.read_only = true;
        // The view says it can send; the window's own flag still holds.
        open(&mut app, 1, vec![message(10, "hello")]);
        assert_eq!(app.focus, Focus::Messages);
        // A paste is dropped and leaves the focus where it was, so q still quits.
        assert_eq!(paste(&mut app, "pasted"), []);
        assert_eq!(app.focus, Focus::Messages);
        press(&mut app, KeyCode::Tab);
        assert_eq!(typed(&mut app, "hello"), []);
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert!(app.drafts.is_empty());
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit());
    }

    #[test]
    fn drafts_are_per_chat() {
        let mut app = connected();
        open(&mut app, 1, vec![message(10, "hello")]);
        typed(&mut app, "for one");
        open(&mut app, 2, vec![message(20, "hi")]);
        typed(&mut app, "for two");
        assert_eq!((draft(&app, 1), draft(&app, 2)), ("for one", "for two"));
        open(&mut app, 1, vec![message(10, "hello")]);
        typed(&mut app, "!");
        assert_eq!((draft(&app, 1), draft(&app, 2)), ("for one!", "for two"));
        let terminal = draw(&mut app, 80, 20);
        let whole = screen(&terminal).join("\n");
        assert!(whole.contains("for one!"), "{whole}");
        assert!(!whole.contains("for two"), "{whole}");
    }

    #[test]
    fn editing_keys_move_and_delete_in_the_draft() {
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        typed(&mut app, "abc");
        for code in [
            KeyCode::Left,
            KeyCode::Left,
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::End,
        ] {
            assert_eq!(press(&mut app, code), []);
        }
        typed(&mut app, "d");
        press(&mut app, KeyCode::Home);
        typed(&mut app, "x");
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.drafts[&1], Draft::with_text("xc", 2));
        // Held with Ctrl or Alt, a letter types nothing; with Shift it types.
        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.on_input(&with(KeyCode::Char('b'), KeyModifiers::ALT));
        app.on_input(&with(KeyCode::Char('C'), KeyModifiers::SHIFT));
        assert_eq!(draft(&app, 1), "xcC");
    }

    #[test]
    fn paste_inserts_and_never_sends() {
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        app.focus = Focus::List;
        assert_eq!(paste(&mut app, "a\nb\n"), []);
        assert_eq!(draft(&app, 1), "a\nb\n");
        assert_eq!(app.focus, Focus::Compose);
        // Line breaks however the terminal sends them.
        paste(&mut app, "c\r\nd\re");
        assert_eq!(draft(&app, 1), "a\nb\nc\nd\ne");
    }

    #[test]
    fn with_no_chat_open_keys_and_pastes_go_nowhere() {
        let mut app = connected();
        app.focus = Focus::Compose;
        assert_eq!(typed(&mut app, "hi"), []);
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert_eq!(app.on_input(&with(KeyCode::Enter, KeyModifiers::ALT)), []);
        app.focus = Focus::List;
        assert_eq!(paste(&mut app, "hello"), []);
        assert!(app.drafts.is_empty());
        assert_eq!(app.focus, Focus::List);
        app.focus = Focus::Messages;
        for code in [
            KeyCode::Up,
            KeyCode::Enter,
            KeyCode::Char('e'),
            KeyCode::Char('1'),
        ] {
            assert_eq!(press(&mut app, code), [], "{code:?}");
        }
        assert_eq!(app.message_cursor, None);
        assert_eq!(app.after_draw(), []);
    }

    #[test]
    fn arrows_and_jk_move_between_messages_and_reveal() {
        let mut app = connected();
        open(&mut app, 1, lines(1..=5));
        app.focus = Focus::Messages;
        for (code, cursor) in [
            (KeyCode::Up, 4),
            (KeyCode::Char('k'), 3),
            (KeyCode::Up, 2),
            (KeyCode::Down, 3),
            (KeyCode::Char('j'), 4),
            (KeyCode::Down, 4),
        ] {
            app.reveal_cursor = false;
            assert_eq!(press(&mut app, code), []);
            assert_eq!(
                (app.message_cursor, app.reveal_cursor),
                (Some(cursor), true),
                "{code:?}"
            );
        }
        presses(&mut app, KeyCode::Char('k'), 10);
        assert_eq!(app.message_cursor, Some(0));
        open(&mut app, 2, Vec::new());
        app.focus = Focus::Messages;
        press(&mut app, KeyCode::Up);
        assert_eq!(app.message_cursor, None);
    }

    #[test]
    fn the_first_press_selects_the_newest_message_on_screen() {
        let mut app = connected();
        open(&mut app, 1, lines(1..=30));
        app.focus = Focus::Messages;
        draw(&mut app, 80, 20);
        for _ in 0..3 {
            app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.messages));
        }
        draw(&mut app, 80, 20);
        let newest_shown = app.areas.message_rows.last().map(|&(_, index)| index);
        assert!(newest_shown < Some(29), "{newest_shown:?}");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.message_cursor, newest_shown);
    }

    #[test]
    fn enter_and_digits_open_the_selected_messages_attachments() {
        let mut app = connected();
        let mut files = message(11, "files");
        files.attachments = vec![photo("a.jpg"), photo("b.jpg")];
        let mut sending = mine(0, "on my way");
        sending.key = MessageKey::Local(1);
        open(&mut app, 1, vec![message(10, "no files"), files, sending]);
        app.focus = Focus::Messages;
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        let open_attachment = |index| Action::OpenAttachment {
            message_id: 11,
            index,
        };
        for (cursor, code, opened) in [
            (0, KeyCode::Enter, None),
            (0, KeyCode::Char('1'), None),
            (1, KeyCode::Enter, Some(open_attachment(0))),
            (1, KeyCode::Char('1'), Some(open_attachment(0))),
            (1, KeyCode::Char('2'), Some(open_attachment(1))),
            (1, KeyCode::Char('3'), None),
            (1, KeyCode::Char('9'), None),
            (2, KeyCode::Enter, None),
        ] {
            app.message_cursor = Some(cursor);
            assert_eq!(
                press(&mut app, code),
                Vec::from_iter(opened),
                "{cursor} {code:?}"
            );
        }
    }

    #[test]
    fn e_copies_a_failed_send_into_the_draft() {
        for (state, copied) in [
            (Some(SendState::NotSent), true),
            (Some(SendState::MaybeSent), true),
            (Some(SendState::Sent), false),
            (Some(SendState::Sending), false),
            (None, false),
        ] {
            let mut app = connected();
            let mut note = mine(5, "running late");
            note.send_state = state;
            open(&mut app, 1, vec![note]);
            app.focus = Focus::Messages;
            app.message_cursor = Some(0);
            assert_eq!(press(&mut app, KeyCode::Char('e')), [], "{state:?}");
            // Typing goes on at the end of the copy, in the compose line.
            typed(&mut app, "!");
            let expected = if copied {
                ("running late!", Focus::Compose)
            } else {
                ("", Focus::Messages)
            };
            assert_eq!((draft(&app, 1), app.focus), expected, "{state:?}");
        }
    }

    #[test]
    fn e_adds_a_failed_send_on_a_new_line_after_what_is_typed() {
        let mut app = connected();
        let mut note = mine(5, "running late");
        note.send_state = Some(SendState::NotSent);
        open(&mut app, 1, vec![note]);
        typed(&mut app, "earlier");
        // Wherever the cursor was, the copy goes after all of the text.
        presses(&mut app, KeyCode::Left, 3);
        press(&mut app, KeyCode::Esc);
        app.message_cursor = Some(0);
        assert_eq!(press(&mut app, KeyCode::Char('e')), []);
        typed(&mut app, "!");
        assert_eq!(
            (draft(&app, 1), app.focus),
            ("earlier\nrunning late!", Focus::Compose)
        );
        // A draft of spaces holds nothing to keep: the copy takes its place.
        app.drafts.insert(1, Draft::with_text("  ", 1));
        press(&mut app, KeyCode::Esc);
        assert_eq!(press(&mut app, KeyCode::Char('e')), []);
        assert_eq!(app.drafts[&1], Draft::with_text("running late", 12));
    }

    #[test]
    fn page_keys_scroll_the_conversation() {
        let mut app = connected();
        open(&mut app, 1, lines(1..=30));
        draw(&mut app, 80, 20);
        // A page is the pane inside its border, less a row kept from the last one.
        let page = app.areas.messages.height - 3;
        for (code, scroll) in [
            (KeyCode::PageUp, page),
            (KeyCode::PageUp, page * 2),
            (KeyCode::PageDown, page),
            (KeyCode::PageDown, 0),
            (KeyCode::PageDown, 0),
        ] {
            assert_eq!(press(&mut app, code), []);
            assert_eq!(app.scroll_from_bottom, scroll, "{code:?}");
        }
        assert_eq!((app.message_cursor, app.focus), (None, Focus::Compose));
    }

    #[test]
    fn click_chat_opens_it() {
        let mut app = connected();
        draw(&mut app, 80, 20);
        let (rect, chat_id) = app.areas.chat_rows[1];
        assert_eq!(chat_id, 2);
        assert_eq!(app.on_input(&click(rect)), [Action::OpenChat { chat_id }]);
        assert_eq!((app.chat_cursor, app.focus), (1, Focus::Compose));
    }

    #[test]
    fn click_placeholder_opens_attachment() {
        let mut app = connected();
        let mut photos = message(11, "two photos");
        photos.attachments = vec![photo("a.jpg"), photo("b.jpg")];
        open(&mut app, 1, vec![message(10, "first"), photos]);
        draw(&mut app, 80, 20);
        let (rect, message_id, index) = app.areas.placeholders[1];
        assert_eq!((message_id, index), (11, 1));
        assert_eq!(
            app.on_input(&click(rect)),
            [Action::OpenAttachment {
                message_id: 11,
                index: 1
            }]
        );
        assert_eq!((app.message_cursor, app.focus), (Some(1), Focus::Messages));
    }

    #[test]
    fn clicks_select_messages_and_focus_compose() {
        let mut app = connected();
        open(
            &mut app,
            1,
            vec![message(10, "first"), message(11, "second")],
        );
        app.focus = Focus::List;
        draw(&mut app, 80, 20);
        let (rect, index) = app.areas.message_rows[0];
        assert_eq!(app.on_input(&click(rect)), []);
        assert_eq!(
            (app.message_cursor, app.focus),
            (Some(index), Focus::Messages)
        );
        assert!(!app.reveal_cursor);
        assert_eq!(app.on_input(&click(app.areas.compose)), []);
        assert_eq!(app.focus, Focus::Compose);
        // The list's border is in no rect a click acts on.
        assert_eq!(app.on_input(&click(app.areas.list)), []);
        assert_eq!(
            (app.focus, app.chat_cursor, app.message_cursor),
            (Focus::Compose, 0, Some(index))
        );
    }

    #[test]
    fn wheel_scrolls_messages() {
        let mut app = connected();
        open(&mut app, 1, lines(1..=30));
        app.message_cursor = Some(29);
        draw(&mut app, 80, 20);
        let pane = app.areas.messages;
        for (kind, scroll) in [
            (MouseEventKind::ScrollUp, 3),
            (MouseEventKind::ScrollUp, 6),
            (MouseEventKind::ScrollDown, 3),
        ] {
            assert_eq!(app.on_input(&mouse(kind, pane)), []);
            assert_eq!(app.scroll_from_bottom, scroll, "{kind:?}");
        }
        // The view moves; the selection stays where it was.
        assert_eq!((app.message_cursor, app.reveal_cursor), (Some(29), false));
        draw(&mut app, 80, 20);
        assert!(!app.areas.newest_on_screen);
        // The compose box takes no wheel.
        app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.compose));
        assert_eq!(app.scroll_from_bottom, 3);
    }

    #[test]
    fn the_wheel_scrolls_the_list_and_its_cursor_with_it() {
        let mut app = app();
        let chats = (1..=30).map(|id| chat(id, &format!("Chat {id}"))).collect();
        app.on_session(SessionEvent::Chats(chats));
        draw(&mut app, 80, 10);
        let list = app.areas.list;
        let wheel = |kind| mouse(kind, list);
        assert_eq!(app.on_input(&wheel(MouseEventKind::ScrollDown)), []);
        assert_eq!((app.list_offset, app.chat_cursor), (3, 3));
        draw(&mut app, 80, 10);
        assert_eq!(app.areas.chat_rows[0].1, 4);
        // At the end of the list only the cursor moves on.
        for _ in 0..10 {
            app.on_input(&wheel(MouseEventKind::ScrollDown));
        }
        assert_eq!((app.list_offset, app.chat_cursor), (23, 29));
        app.on_input(&wheel(MouseEventKind::ScrollUp));
        assert_eq!((app.list_offset, app.chat_cursor), (20, 26));
        for _ in 0..10 {
            app.on_input(&wheel(MouseEventKind::ScrollUp));
        }
        assert_eq!((app.list_offset, app.chat_cursor), (0, 0));
    }

    #[test]
    fn releases_are_ignored() {
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        typed(&mut app, "hi");
        let not_pressed =
            |code, kind| Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            for code in [KeyCode::Char('x'), KeyCode::Enter, KeyCode::Tab] {
                assert_eq!(app.on_input(&not_pressed(code, kind)), []);
            }
        }
        assert_eq!((draft(&app, 1), app.focus), ("hi", Focus::Compose));
        app.focus = Focus::List;
        app.on_input(&not_pressed(KeyCode::Char('q'), KeyEventKind::Release));
        assert!(!app.should_quit());
    }

    #[test]
    fn other_events_do_nothing() {
        let mut app = connected();
        open(&mut app, 1, vec![message(10, "hello")]);
        draw(&mut app, 80, 20);
        let before = (app.focus, app.chat_cursor, app.message_cursor);
        let row = app.areas.chat_rows[1].0;
        for event in [
            Event::Resize(80, 24),
            Event::FocusGained,
            key(KeyCode::F(5)),
            mouse(MouseEventKind::Moved, row),
            mouse(MouseEventKind::Down(MouseButton::Right), row),
            mouse(MouseEventKind::Up(MouseButton::Left), row),
        ] {
            assert_eq!(app.on_input(&event), [], "{event:?}");
        }
        assert_eq!((app.focus, app.chat_cursor, app.message_cursor), before);
        assert_eq!(draft(&app, 1), "");
        assert!(!app.should_quit());
    }

    #[test]
    fn of_the_mouse_only_clicks_and_the_wheel_are_acted_on() {
        let at = Rect::new(0, 0, 1, 1);
        for (kind, acted_on) in [
            (MouseEventKind::Down(MouseButton::Left), true),
            (MouseEventKind::ScrollUp, true),
            (MouseEventKind::ScrollDown, true),
            (MouseEventKind::Moved, false),
            (MouseEventKind::Drag(MouseButton::Left), false),
            (MouseEventKind::Up(MouseButton::Left), false),
            (MouseEventKind::Down(MouseButton::Right), false),
            (MouseEventKind::ScrollLeft, false),
        ] {
            assert_eq!(acts_on(&mouse(kind, at)), acted_on, "{kind:?}");
        }
        for event in [
            key(KeyCode::Char('x')),
            Event::Paste("x".to_owned()),
            Event::Resize(80, 24),
        ] {
            assert!(acts_on(&event), "{event:?}");
        }
    }

    #[test]
    fn newest_on_screen_marks_seen_once() {
        let mut app = connected();
        open(&mut app, 1, lines(1..=3));
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), [Action::Seen { chat_id: 1 }]);
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), []);
        // A new newest message on screen is seen again.
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=4),
        ))));
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), [Action::Seen { chat_id: 1 }]);
        // Scrolled off screen, it is not.
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=40),
        ))));
        app.scroll_from_bottom = 10;
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), []);
    }

    #[test]
    fn top_of_history_loads_older() {
        let mut app = connected();
        let mut view = conversation(1, lines(1..=30));
        view.has_older = true;
        open_view(&mut app, view);
        draw(&mut app, 80, 20);
        // A full pane leaves the oldest message off screen until it is scrolled to.
        assert_eq!(app.after_draw(), [Action::Seen { chat_id: 1 }]);
        let pane = app.areas.messages;
        for _ in 0..30 {
            assert_eq!(app.on_input(&mouse(MouseEventKind::ScrollUp, pane)), []);
        }
        draw(&mut app, 80, 20);
        assert!(app.areas.oldest_on_screen);
        assert_eq!(app.after_draw(), [Action::LoadOlder]);
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), []);
    }

    #[test]
    fn older_pages_load_once_per_oldest_message_while_more_may_exist() {
        let mut app = connected();
        let mut view = conversation(1, lines(11..=40));
        view.has_older = true;
        open_view(&mut app, view.clone());
        app.focus = Focus::Messages;
        let shown = |app: &mut App, view: &ConversationView| {
            app.on_session(SessionEvent::Conversation(Some(view.clone())));
            draw(app, 80, 20);
            app.after_draw()
        };
        presses(&mut app, KeyCode::Up, 40);
        assert_eq!(shown(&mut app, &view), [Action::LoadOlder]);
        // Nothing more is asked while the session loads, nor once a failed load ends.
        view.loading_older = true;
        assert_eq!(shown(&mut app, &view), []);
        view.loading_older = false;
        assert_eq!(shown(&mut app, &view), []);
        // Down and back up asks again.
        presses(&mut app, KeyCode::Down, 40);
        assert_eq!(shown(&mut app, &view), [Action::Seen { chat_id: 1 }]);
        presses(&mut app, KeyCode::Up, 40);
        assert_eq!(shown(&mut app, &view), [Action::LoadOlder]);
        // The older page comes in above the view, and its oldest asks once scrolled to.
        view.messages = lines(1..=40);
        assert_eq!(shown(&mut app, &view), []);
        presses(&mut app, KeyCode::Up, 40);
        assert_eq!(shown(&mut app, &view), [Action::LoadOlder]);
        // With nothing older, nothing is asked.
        view.has_older = false;
        presses(&mut app, KeyCode::Down, 40);
        assert_eq!(shown(&mut app, &view), [Action::Seen { chat_id: 1 }]);
        presses(&mut app, KeyCode::Up, 40);
        assert_eq!(shown(&mut app, &view), []);
    }

    fn placeholder_for(app: &App, msg_id: i64, idx: usize) -> Rect {
        app.areas
            .placeholders
            .iter()
            .find(|&&(_, id, i)| id == msg_id && i == idx)
            .map_or_else(
                || panic!("missing placeholder ({msg_id}, {idx})"),
                |&(rect, ..)| rect,
            )
    }

    #[test]
    fn click_and_keys_load_or_open_by_preview_state() {
        let ready_path = PathBuf::from("/tmp/ready.jpg");
        let decode_bad = PathBuf::from("/tmp/decode_bad.jpg");

        let mut p_none = photo("none.jpg");
        p_none.preview = PreviewState::None;
        let mut p_loading = photo("loading.jpg");
        p_loading.preview = PreviewState::Loading;
        let mut p_ready = photo("ready.jpg");
        p_ready.preview = PreviewState::Ready(ready_path);
        let mut p_failed = photo("failed.jpg");
        p_failed.preview = PreviewState::Failed("sips failed".to_owned());
        let mut p_decode_err = photo("decode_err.jpg");
        p_decode_err.preview = PreviewState::Ready(decode_bad.clone());

        let mut m10 = message(10, "pair one");
        m10.attachments = vec![p_none, p_loading];
        let mut m11 = message(11, "pair two");
        m11.attachments = vec![p_ready, p_failed];
        let mut m12 = message(12, "decode error");
        m12.attachments = vec![p_decode_err];

        let (mut app, backend) = app_with_images();
        backend.set_prepare_error(&decode_bad, "bad scan");
        app.on_session(SessionEvent::Link(LinkState::Connected));
        app.on_session(SessionEvent::Chats(vec![chat(1, "Avery Example")]));
        open(&mut app, 1, vec![m10, m11, m12]);
        finish_decodes(&mut app, &backend);
        draw(&mut app, 100, 40);

        let load = |message_id, index| [Action::LoadPreview { message_id, index }];
        let open_att = |message_id, index| [Action::OpenAttachment { message_id, index }];

        // None -> LoadPreview; Loading -> LoadPreview; Ready -> OpenAttachment; Failed -> OpenAttachment.
        assert_eq!(
            app.on_input(&click(placeholder_for(&app, 10, 0))),
            load(10, 0)
        );
        assert_eq!(
            app.on_input(&click(placeholder_for(&app, 10, 1))),
            load(10, 1)
        );
        assert_eq!(
            app.on_input(&click(placeholder_for(&app, 11, 0))),
            open_att(11, 0)
        );
        assert_eq!(
            app.on_input(&click(placeholder_for(&app, 11, 1))),
            open_att(11, 1)
        );
        assert_eq!(
            app.on_input(&click(placeholder_for(&app, 12, 0))),
            open_att(12, 0)
        );

        let photo_rect = app
            .areas
            .photos
            .iter()
            .find(|&&(_, id, i)| id == 11 && i == 0)
            .map_or_else(|| panic!("ready photo hit area"), |&(rect, ..)| rect);
        assert_eq!(app.on_input(&click(photo_rect)), open_att(11, 0));

        app.focus = Focus::Messages;
        for (cursor, code, expected) in [
            (0, KeyCode::Enter, load(10, 0)),
            (0, KeyCode::Char('1'), load(10, 0)),
            (0, KeyCode::Char('2'), load(10, 1)),
            (1, KeyCode::Enter, open_att(11, 0)),
            (1, KeyCode::Char('1'), open_att(11, 0)),
            (1, KeyCode::Char('2'), open_att(11, 1)),
            (2, KeyCode::Enter, open_att(12, 0)),
            (2, KeyCode::Char('1'), open_att(12, 0)),
        ] {
            app.message_cursor = Some(cursor);
            assert_eq!(press(&mut app, code), expected, "{cursor} {code:?}");
        }
    }

    #[test]
    fn non_photo_and_disabled_images_always_open_attachment() {
        let mut p_none = photo("none.jpg");
        p_none.preview = PreviewState::None;
        let mut p_loading = photo("loading.jpg");
        p_loading.preview = PreviewState::Loading;
        let file = AttachmentView {
            kind: AttachmentKind::File,
            name: "doc.pdf".to_owned(),
            bytes: Some(100),
            preview: PreviewState::None,
        };
        let missing = AttachmentView {
            kind: AttachmentKind::Missing,
            name: "gone.jpg".to_owned(),
            bytes: None,
            preview: PreviewState::None,
        };
        let mut m10 = message(10, "mixed");
        m10.attachments = vec![p_none, p_loading, file, missing];

        let (mut app, _) = app_with_images();
        app.on_session(SessionEvent::Link(LinkState::Connected));
        app.on_session(SessionEvent::Chats(vec![chat(1, "Avery Example")]));
        open(&mut app, 1, vec![m10.clone()]);
        draw(&mut app, 100, 30);

        let open_att = |index| {
            [Action::OpenAttachment {
                message_id: 10,
                index,
            }]
        };
        assert_eq!(
            app.on_input(&click(placeholder_for(&app, 10, 2))),
            open_att(2)
        );
        assert_eq!(
            app.on_input(&click(placeholder_for(&app, 10, 3))),
            open_att(3)
        );
        app.focus = Focus::Messages;
        app.message_cursor = Some(0);
        assert_eq!(press(&mut app, KeyCode::Char('3')), open_att(2));
        assert_eq!(press(&mut app, KeyCode::Char('4')), open_att(3));

        // With images disabled (`images = None`), None / Loading photos open the original directly.
        let mut plain = connected();
        open(&mut plain, 1, vec![m10]);
        draw(&mut plain, 100, 20);
        assert_eq!(
            plain.on_input(&click(placeholder_for(&plain, 10, 0))),
            open_att(0)
        );
        assert_eq!(
            plain.on_input(&click(placeholder_for(&plain, 10, 1))),
            open_att(1)
        );
        plain.focus = Focus::Messages;
        plain.message_cursor = Some(0);
        assert_eq!(press(&mut plain, KeyCode::Enter), open_att(0));
        assert_eq!(press(&mut plain, KeyCode::Char('2')), open_att(1));
    }

    #[test]
    fn focus_gain_resize_and_ctrl_l_retransmit_images() {
        let (mut app, backend) = app_with_images();
        app.on_session(SessionEvent::Link(LinkState::Connected));
        app.on_session(SessionEvent::Chats(vec![chat(1, "Avery Example")]));
        let mut msg1 = message(10, "photo one");
        let mut att1 = photo("a.jpg");
        att1.preview = PreviewState::Ready(PathBuf::from("/tmp/a.jpg"));
        msg1.attachments = vec![att1];
        open(&mut app, 1, vec![msg1.clone()]);

        // Decode and draw once while focused so photo 1 has been transmitted.
        finish_decodes(&mut app, &backend);
        draw(&mut app, 100, 25);
        assert_eq!(app.take_decode_jobs(), []);
        assert_eq!(app.take_kitty_deletes(), None);
        assert!(!app.take_clear_screen());

        // FocusLost -> FocusGained with no new transmits does 0 deletes and 0 re-decodes.
        assert_eq!(app.on_input(&Event::FocusLost), []);
        assert!(!app.terminal_focused());
        assert_eq!(app.on_input(&Event::FocusGained), []);
        assert!(app.terminal_focused());
        assert_eq!(app.take_decode_jobs(), []);
        assert_eq!(app.take_kitty_deletes(), None);
        assert!(!app.take_clear_screen());

        // Resize without width change does 0 deletes and 0 re-decodes.
        assert_eq!(app.on_input(&Event::Resize(100, 26)), []);
        draw(&mut app, 100, 26);
        assert_eq!(app.take_decode_jobs(), []);
        assert_eq!(app.take_kitty_deletes(), None);
        assert!(!app.take_clear_screen());

        // FocusLost -> second photo arrives and transmits while unfocused -> FocusGained
        // retransmits ONLY photo 2, leaving photo 1 untouched.
        assert_eq!(app.on_input(&Event::FocusLost), []);
        let mut msg2 = message(11, "photo two");
        let mut att2 = photo("b.jpg");
        att2.preview = PreviewState::Ready(PathBuf::from("/tmp/b.jpg"));
        msg2.attachments = vec![att2];
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![msg1, msg2],
        ))));
        draw(&mut app, 100, 25);
        finish_decodes(&mut app, &backend);
        draw(&mut app, 100, 25);
        assert_eq!(app.take_kitty_deletes(), None);

        assert_eq!(app.on_input(&Event::FocusGained), []);
        let jobs = app.take_decode_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].key, (11, 0));
        assert_eq!(
            app.take_kitty_deletes(),
            crate::images::kitty_delete_sequence(&[2], false)
        );
        assert!(!app.take_clear_screen());

        finish_jobs(&mut app, &backend, jobs);
        draw(&mut app, 100, 25);

        // Ctrl-L forces a full retransmit of all photos, emits kitty deletes, and sets
        // clear_screen in every focus.
        let ctrl_l = with(KeyCode::Char('l'), KeyModifiers::CONTROL);
        for focus in [Focus::List, Focus::Messages, Focus::Compose] {
            app.focus = focus;
            if focus == Focus::Compose {
                typed(&mut app, "hi");
            }
            app.retransmit_images();
            finish_decodes(&mut app, &backend);
            draw(&mut app, 100, 25);
            let _ = app.take_kitty_deletes();

            assert_eq!(app.on_input(&ctrl_l), [], "{focus:?}");
            assert_eq!(app.take_decode_jobs().len(), 2, "{focus:?}");
            assert!(app.take_kitty_deletes().is_some(), "{focus:?}");
            assert!(app.take_clear_screen(), "{focus:?}");
            assert!(!app.take_clear_screen(), "{focus:?}");
            if focus == Focus::Compose {
                assert_eq!(draft(&app, 1), "hi");
            }
        }
    }

    #[test]
    fn user_scroll_cursor_and_send_clear_scroll_anchor() {
        let mut app = connected();
        open(&mut app, 1, lines(1..=30));
        draw(&mut app, 80, 20);

        app.scroll_anchor = Some((MessageKey::Row(15), 0));
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.scroll_anchor, None);

        app.scroll_anchor = Some((MessageKey::Row(15), 0));
        app.focus = Focus::Messages;
        press(&mut app, KeyCode::Up);
        assert_eq!(app.scroll_anchor, None);

        app.scroll_anchor = Some((MessageKey::Row(15), 0));
        app.focus = Focus::Compose;
        typed(&mut app, "hello");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "hello".to_owned()
            }]
        );
        assert_eq!(app.scroll_anchor, None);
    }

    fn connected_vim() -> App {
        let mut app = connected();
        app.vim = true;
        app
    }

    #[test]
    fn vim_disabled_preserves_existing_pane_and_compose_behavior() {
        let mut app = connected();
        open(&mut app, 1, lines(1..=20));
        typed(&mut app, "hello");
        // Single Esc leaves Compose immediately when vim = false.
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert_eq!(app.focus, Focus::Messages);
        // Vim-only pane keys do nothing when vim = false.
        for event in [
            key(KeyCode::Char('h')),
            key(KeyCode::Char('i')),
            key(KeyCode::Char('a')),
            key(KeyCode::Char('g')),
            key(KeyCode::Char('g')),
            key(KeyCode::Char('G')),
            with(KeyCode::Char('d'), KeyModifiers::CONTROL),
            with(KeyCode::Char('u'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(app.on_input(&event), [], "{event:?}");
        }
        assert_eq!(app.focus, Focus::Messages);
        assert_eq!(app.message_cursor, None);
        assert_eq!(app.scroll_from_bottom, 0);

        app.focus = Focus::List;
        for event in [
            key(KeyCode::Char('l')),
            key(KeyCode::Char('i')),
            key(KeyCode::Char('G')),
            with(KeyCode::Char('d'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(app.on_input(&event), [], "{event:?}");
        }
        assert_eq!(app.focus, Focus::List);
        assert_eq!(app.chat_cursor, 0);
    }

    #[test]
    fn vim_compose_modal_transitions_and_double_esc() {
        let mut app = connected_vim();
        let mut failed = mine(10, "retry me");
        failed.send_state = Some(SendState::NotSent);
        open(&mut app, 1, vec![failed]);
        draw(&mut app, 80, 24);

        // open_chat starts in Compose Insert mode.
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));
        typed(&mut app, "hi👍");
        assert_eq!(app.drafts[&1].cursor(), 6);

        // First Esc switches Insert -> Normal and clamps cursor back onto '👍' (byte 2).
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Normal));
        assert_eq!(app.drafts[&1].cursor(), 2);

        // Pending operator canceled by Esc stays in Normal mode.
        assert_eq!(press(&mut app, KeyCode::Char('d')), []);
        assert_eq!(app.pending_key, Some(PendingKey::D));
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert_eq!(app.pending_key, None);
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Normal));

        // Second Esc leaves Compose -> Messages.
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert_eq!(app.focus, Focus::Messages);

        // Clicking compose re-enters Insert mode.
        assert_eq!(app.on_input(&click(app.areas.compose)), []);
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));

        // Esc -> Normal, then paste re-enters Insert mode.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.vim_mode, VimMode::Normal);
        paste(&mut app, "!");
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));
        assert_eq!(draft(&app, 1), "hi!👍");

        // Enter in Normal mode sends just like Insert mode.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.vim_mode, VimMode::Normal);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "hi!👍".to_owned()
            }]
        );

        // copy_failed_send ('e' in Messages) enters Compose in Insert mode.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Messages);
        app.message_cursor = Some(0);
        press(&mut app, KeyCode::Char('e'));
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));
        assert_eq!(draft(&app, 1), "retry me");

        // Tab away clears pending key and Tab back enters Insert mode.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(app.pending_key, Some(PendingKey::C));
        press(&mut app, KeyCode::Tab);
        assert_eq!((app.focus, app.pending_key), (Focus::List, None));
        press(&mut app, KeyCode::BackTab);
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));
    }

    #[test]
    fn vim_compose_motions_edits_unicode_and_undo() {
        let mut app = connected_vim();
        open(&mut app, 1, Vec::new());

        // Type two lines using Ctrl-J, then verify Esc + undo groups the Insert session.
        typed(&mut app, "  aé 👍foo");
        app.on_input(&with(KeyCode::Char('j'), KeyModifiers::CONTROL));
        typed(&mut app, "second line");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nsecond line");

        // Normal motions: k, 0, ^, $, h, l, w, b, e, j, gg, G.
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('^'));
        assert_eq!(app.drafts[&1].cursor(), 2); // 'a'
        press(&mut app, KeyCode::Char('0'));
        assert_eq!(app.drafts[&1].cursor(), 0);
        // "  aé 👍foo\nsecond line":
        // 'a'=2, 'é'=3..5, ' '=5, '👍'=6..10, 'f'=10, 'o'=11, 'o'=12, '\n'=13, 's'=14
        press(&mut app, KeyCode::Char('$'));
        assert_eq!(app.drafts[&1].cursor(), 12); // second 'o' of "foo"
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.drafts[&1].cursor(), 11);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.drafts[&1].cursor(), 12);
        press(&mut app, KeyCode::Char('b'));
        assert_eq!(app.drafts[&1].cursor(), 10); // 'f'
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(app.drafts[&1].cursor(), 12); // 'o'
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.drafts[&1].cursor(), 14); // 's' of "second"
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.drafts[&1].cursor(), 14);
        typed(&mut app, "gg");
        assert_eq!(app.drafts[&1].cursor(), 2); // 'a'

        // Replace multibyte char with r<char>, delete with x, undo both.
        press(&mut app, KeyCode::Char('l')); // 'é'
        typed(&mut app, "rX");
        assert_eq!(draft(&app, 1), "  aX 👍foo\nsecond line");
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(draft(&app, 1), "  a 👍foo\nsecond line");
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "  aX 👍foo\nsecond line");
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "  aé 👍foo\nsecond line");

        // dw, cw, D, C, dd, cc, o, O, i, a, I, A.
        press(&mut app, KeyCode::Char('j')); // line 2: "second line"
        press(&mut app, KeyCode::Char('0'));
        typed(&mut app, "dw");
        assert_eq!(draft(&app, 1), "  aé 👍foo\nline");
        typed(&mut app, "cw");
        assert_eq!(app.vim_mode, VimMode::Insert);
        typed(&mut app, "row");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nrow");
        // Single u undoes the entire cw + typed insert session!
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "  aé 👍foo\nline");

        typed(&mut app, "cc");
        assert_eq!(app.vim_mode, VimMode::Insert);
        typed(&mut app, "replaced");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced");

        press(&mut app, KeyCode::Char('o'));
        typed(&mut app, "below");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('O'));
        typed(&mut app, "above");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\nabove\nbelow");

        // D deletes to EOL; C deletes to EOL and enters Insert.
        press(&mut app, KeyCode::Char('0'));
        press(&mut app, KeyCode::Char('l'));
        press(&mut app, KeyCode::Char('D'));
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\na\nbelow");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('0'));
        press(&mut app, KeyCode::Char('C'));
        assert_eq!(app.vim_mode, VimMode::Insert);
        typed(&mut app, "end");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\na\nend");

        // dd deletes current line.
        typed(&mut app, "dd");
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\na");

        // i, a, I, A enter Insert at expected positions.
        press(&mut app, KeyCode::Char('A'));
        typed(&mut app, "!");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\na!");
        press(&mut app, KeyCode::Char('I'));
        typed(&mut app, ">");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\n>a!");
        press(&mut app, KeyCode::Char('a'));
        typed(&mut app, "1");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('i'));
        typed(&mut app, "0");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\n>a10!");

        // Invalid second key for pending operator cancels cleanly.
        typed(&mut app, "dz");
        assert_eq!(app.pending_key, None);
        assert_eq!(draft(&app, 1), "  aé 👍foo\nreplaced\n>a10!");
    }

    #[test]
    fn vim_pane_navigation_and_preserved_bindings() {
        let mut app = app();
        app.vim = true;
        app.on_session(SessionEvent::Link(LinkState::Connected));
        let many_chats: Vec<_> = (1..=25).map(|i| chat(i, &format!("Chat {i}"))).collect();
        app.on_session(SessionEvent::Chats(many_chats));
        let mut view = conversation(1, lines(1..=40));
        view.has_older = true;
        let mut m1 = message(41, "with photo");
        m1.attachments = vec![photo("one.jpg"), photo("two.jpg")];
        view.messages.push(m1);
        open_view(&mut app, view);
        draw(&mut app, 80, 20);

        // List Vim navigation: G, gg, Ctrl-D, Ctrl-U, l, i/a.
        app.focus = Focus::List;
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.chat_cursor, 24);
        typed(&mut app, "gg");
        assert_eq!(app.chat_cursor, 0);
        assert_eq!(app.list_offset, 0);
        app.on_input(&with(KeyCode::Char('d'), KeyModifiers::CONTROL));
        let after_down = app.chat_cursor;
        assert!(after_down > 0);
        app.on_input(&with(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.chat_cursor, 0);
        // Non-g after g cancels pending g without running the second key.
        typed(&mut app, "gq");
        assert!(!app.should_quit());
        assert_eq!(app.pending_key, None);

        // l moves List -> Messages, h moves Messages -> List.
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.focus, Focus::Messages);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.focus, Focus::List);

        // i / a from List jumps to Compose Insert mode when writable.
        press(&mut app, KeyCode::Char('i'));
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Messages);

        // Messages Vim navigation: gg (oldest / top -> triggers LoadOlder), G (newest / bottom),
        // Ctrl-U / Ctrl-D (half-page up/down), a -> Compose Insert.
        typed(&mut app, "gg");
        assert_eq!(app.message_cursor, Some(0));
        draw(&mut app, 80, 20);
        assert!(app.areas.oldest_on_screen);
        assert_eq!(app.after_draw(), [Action::LoadOlder]);

        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.message_cursor, Some(40));
        assert_eq!(app.scroll_from_bottom, 0);
        draw(&mut app, 80, 20);
        assert!(app.areas.newest_on_screen);

        app.on_input(&with(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.scroll_from_bottom > 0);
        app.on_input(&with(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.scroll_from_bottom, 0);

        // Preserved bindings: 1-9 attachment open, r reconnect, q quit.
        assert_eq!(
            press(&mut app, KeyCode::Char('2')),
            [Action::OpenAttachment {
                message_id: 41,
                index: 1
            }]
        );
        assert_eq!(press(&mut app, KeyCode::Char('r')), [Action::Reconnect]);
        press(&mut app, KeyCode::Char('a'));
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));

        // Read-only prevents i/a from entering Compose.
        app.read_only = true;
        app.focus = Focus::Messages;
        press(&mut app, KeyCode::Char('i'));
        assert_eq!(app.focus, Focus::Messages);
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit());
    }

    #[test]
    fn ctrl_n_and_ctrl_p_switch_chats_from_any_pane_and_clamp() {
        let ctrl_n = with(KeyCode::Char('n'), KeyModifiers::CONTROL);
        let ctrl_p = with(KeyCode::Char('p'), KeyModifiers::CONTROL);

        for vim in [false, true] {
            let mut app = connected();
            app.vim = vim;

            // With no chat open, Ctrl-N steps from chat_cursor (0 -> 1).
            assert_eq!(app.on_input(&ctrl_n), [Action::OpenChat { chat_id: 2 }]);
            assert_eq!((app.chat_cursor, app.opened), (1, Some(2)));
            assert_eq!(app.focus, Focus::Compose);

            // Works from Compose (even in Normal mode when vim=true).
            if vim {
                press(&mut app, KeyCode::Esc);
                assert_eq!(app.vim_mode, VimMode::Normal);
            }
            assert_eq!(app.on_input(&ctrl_n), [Action::OpenChat { chat_id: 3 }]);
            assert_eq!((app.chat_cursor, app.opened), (2, Some(3)));
            if vim {
                assert_eq!(app.vim_mode, VimMode::Insert);
            }

            // Clamped at the last chat: no redundant OpenChat.
            assert_eq!(app.on_input(&ctrl_n), []);
            assert_eq!((app.chat_cursor, app.opened), (2, Some(3)));

            // Works from Messages, stepping relative to `opened` even if chat_cursor moved.
            app.focus = Focus::Messages;
            app.chat_cursor = 0;
            assert_eq!(app.on_input(&ctrl_p), [Action::OpenChat { chat_id: 2 }]);
            assert_eq!((app.chat_cursor, app.opened), (1, Some(2)));

            // Works from List down to index 0 and clamps at 0.
            app.focus = Focus::List;
            assert_eq!(app.on_input(&ctrl_p), [Action::OpenChat { chat_id: 1 }]);
            assert_eq!((app.chat_cursor, app.opened), (0, Some(1)));
            assert_eq!(app.on_input(&ctrl_p), []);
            assert_eq!((app.chat_cursor, app.opened), (0, Some(1)));
        }

        // Empty list is a safe no-op.
        let mut empty = App::new(false, true);
        assert_eq!(empty.on_input(&ctrl_n), []);
        assert_eq!(empty.on_input(&ctrl_p), []);
    }

    #[test]
    fn ctrl_k_quick_switcher_filters_navigates_pastes_clicks_and_updates_safely() {
        let ctrl_k = with(KeyCode::Char('k'), KeyModifiers::CONTROL);
        let ctrl_n = with(KeyCode::Char('n'), KeyModifiers::CONTROL);
        let ctrl_p = with(KeyCode::Char('p'), KeyModifiers::CONTROL);
        let ctrl_c = with(KeyCode::Char('c'), KeyModifiers::CONTROL);

        let mut app = connected();
        open(&mut app, 1, Vec::new());
        typed(&mut app, "keep draft");
        assert_eq!(app.focus, Focus::Compose);

        // Open switcher from Compose, filter case-insensitively, navigate, and open on Enter.
        assert_eq!(app.on_input(&ctrl_k), []);
        assert!(app.switcher.is_some());
        typed(&mut app, "EXAMP");
        assert_eq!(draft(&app, 1), "keep draft");
        assert_eq!(app.switcher_matches().len(), 2); // Avery Example, Casey Example

        // Down / Ctrl-N / Up / Ctrl-P move and clamp selection.
        assert_eq!(press(&mut app, KeyCode::Down), []);
        assert_eq!(app.switcher.as_ref().unwrap().cursor, 1);
        assert_eq!(app.on_input(&ctrl_n), []);
        assert_eq!(app.switcher.as_ref().unwrap().cursor, 1);
        assert_eq!(app.on_input(&ctrl_p), []);
        assert_eq!(app.switcher.as_ref().unwrap().cursor, 0);
        assert_eq!(press(&mut app, KeyCode::Down), []);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChat { chat_id: 3 }]
        );
        assert!(app.switcher.is_none());
        assert_eq!(app.opened, Some(3));

        // Paste goes into switcher query (NOT compose), Backspace resets cursor, Esc dismisses.
        assert_eq!(app.on_input(&ctrl_k), []);
        paste(&mut app, "book\nclub");
        assert_eq!(app.switcher.as_ref().unwrap().query, "book club");
        assert_eq!(draft(&app, 3), "");
        assert_eq!(app.switcher_matches().len(), 1);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.switcher.as_ref().unwrap().query, "book clu");
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert!(app.switcher.is_none());
        assert_eq!(app.opened, Some(3));

        // Second Ctrl-K dismisses cleanly.
        assert_eq!(app.on_input(&ctrl_k), []);
        assert!(app.switcher.is_some());
        assert_eq!(app.on_input(&ctrl_k), []);
        assert!(app.switcher.is_none());

        // set_chats shrinking while switcher is open safely re-clamps selection.
        assert_eq!(app.on_input(&ctrl_k), []);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.switcher.as_ref().unwrap().cursor, 2);
        app.on_session(SessionEvent::Chats(vec![chat(1, "Avery Example")]));
        assert_eq!(app.switcher.as_ref().unwrap().cursor, 0);

        // No-match Enter stays open safely.
        typed(&mut app, "zzzz");
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert!(app.switcher.is_some());

        // Mouse interactions: click inside keeps open, click row opens chat, click outside dismisses.
        app.on_session(SessionEvent::Chats(vec![
            chat(1, "Avery Example"),
            chat(2, "Book Club"),
        ]));
        app.switcher.as_mut().unwrap().query.clear();
        draw(&mut app, 80, 24);
        let popup = app.areas.switcher.expect("switcher drawn");
        // Click top border (inside popup, not a row): stays open.
        assert_eq!(app.on_input(&click(Rect::new(popup.x, popup.y, 1, 1))), []);
        assert!(app.switcher.is_some());
        // Wheel moves cursor inside switcher.
        assert_eq!(app.on_input(&mouse(MouseEventKind::ScrollDown, popup)), []);
        assert_eq!(app.switcher.as_ref().unwrap().cursor, 1);
        assert_eq!(app.on_input(&mouse(MouseEventKind::ScrollUp, popup)), []);
        assert_eq!(app.switcher.as_ref().unwrap().cursor, 0);
        // Click second match row opens chat 2 and closes switcher.
        let second_row = app.areas.switcher_rows[1].0;
        assert_eq!(
            app.on_input(&click(second_row)),
            [Action::OpenChat { chat_id: 2 }]
        );
        assert!(app.switcher.is_none());

        // Reopen, draw, click outside popup (0, 0) dismisses without opening another chat.
        assert_eq!(app.on_input(&ctrl_k), []);
        draw(&mut app, 80, 24);
        assert_eq!(app.on_input(&click(Rect::new(0, 0, 1, 1))), []);
        assert!(app.switcher.is_none());

        // Ctrl-C still quits while switcher is open.
        assert_eq!(app.on_input(&ctrl_k), []);
        assert_eq!(app.on_input(&ctrl_c), []);
        assert!(app.should_quit());
    }

    #[test]
    fn vim_noop_edits_and_empty_paste_do_not_create_phantom_undo_entries() {
        let mut app = connected_vim();
        open(&mut app, 1, Vec::new());

        // Type "ab" as one Insert session (undo stack has 1 entry: "").
        typed(&mut app, "ab");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app, 1), "ab");

        // Re-enter Insert at col 0, press Backspace (no-op), leave Insert.
        press(&mut app, KeyCode::Char('0'));
        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Esc);

        // Re-enter Insert at EOL, press Delete (no-op), leave Insert.
        press(&mut app, KeyCode::Char('A'));
        press(&mut app, KeyCode::Delete);
        press(&mut app, KeyCode::Esc);

        // Empty paste in Normal mode is a no-op and does not push a phantom undo entry.
        paste(&mut app, "");
        assert_eq!(app.vim_mode, VimMode::Normal);

        // One `u` must jump straight back to "" (proving no phantom entries were pushed).
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "");
    }

    #[test]
    fn vim_mouse_click_wheel_and_empty_step_chat_clear_pending_key() {
        let mut app = connected_vim();
        open(&mut app, 1, lines(1..=10));
        draw(&mut app, 80, 24);
        app.focus = Focus::Messages;

        // Pending `g` cleared by clicking a message row in the same pane.
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.pending_key, Some(PendingKey::G));
        let msg_rect = app.areas.message_rows[0].0;
        assert_eq!(app.on_input(&click(msg_rect)), []);
        assert_eq!(app.pending_key, None);

        // Pending `g` cleared by mouse wheel in the same pane.
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.pending_key, Some(PendingKey::G));
        assert_eq!(
            app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.messages)),
            []
        );
        assert_eq!(app.pending_key, None);

        // Pending `g` cleared by Ctrl-N on an empty chat list.
        app.on_session(SessionEvent::Chats(Vec::new()));
        app.focus = Focus::List;
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.pending_key, Some(PendingKey::G));
        assert_eq!(
            app.on_input(&with(KeyCode::Char('n'), KeyModifiers::CONTROL)),
            []
        );
        assert_eq!(app.pending_key, None);
    }
}
