//! Keys, clicks, the wheel and pastes, turned into changes to the window and actions for the
//! session.

use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use tapback_core::session::{
    Action, AttachmentKind, Body, LinkState, MessageKey, MessageView, PreviewState, SendState,
};

use crate::app::{
    App, AttachPromptState, ComposeTarget, Focus, NewChatState, NewChatTarget, PendingKey,
    SEARCH_DEBOUNCE, SearchState, SearchTarget, VimMode,
};
use crate::attach_prompt::{complete_path, inspect_attachment, normalize_path_input};
use crate::compose::Draft;
use crate::state::UiState;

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
            Event::Paste(text) => self.paste(text),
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
            self.newer_asked = None;
            if !self.initial_open_attempted
                && self.opened.is_none()
                && let Some(chat_id) = self.selected_chat_id()
            {
                self.initial_open_attempted = true;
                self.opened = Some(chat_id);
                return vec![Action::OpenChat { chat_id }];
            }
            return Vec::new();
        };
        let mut actions = Vec::new();
        let disconnected = matches!(
            self.link,
            LinkState::Reconnecting { .. } | LinkState::Failed { .. }
        );
        // Each is asked once while its message stays on screen: every frame would otherwise
        // ask again. Leaving the screen forgets it, so scrolling away and back retries a load
        // that failed.
        let newest = conversation
            .messages
            .last()
            .map(|message| message.key)
            .filter(|_| self.areas.newest_on_screen);
        if conversation.has_newer {
            self.seen_newest = None;
            if newest.is_none() {
                self.newer_asked = None;
            } else if !disconnected && newest != self.newer_asked && !conversation.loading_newer {
                actions.push(Action::LoadNewer);
                self.newer_asked = newest;
            }
        } else {
            self.newer_asked = None;
            if newest.is_some() && newest != self.seen_newest {
                actions.push(Action::Seen {
                    chat_id: conversation.chat_id,
                });
            }
            self.seen_newest = newest;
        }
        let oldest = conversation
            .messages
            .first()
            .map(|message| message.key)
            .filter(|_| self.areas.oldest_on_screen);
        if oldest.is_none() {
            self.older_asked = None;
        } else if !disconnected
            && oldest != self.older_asked
            && conversation.has_older
            && !conversation.loading_older
        {
            actions.push(Action::LoadOlder);
            self.older_asked = oldest;
        }
        actions
    }

    fn on_key(&mut self, key: KeyEvent) -> Vec<Action> {
        self.status_hint = None;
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
                _ => {}
            }
        }
        if self.attach_prompt.open {
            return self.attach_prompt_key(key);
        }
        if ctrl {
            match key.code {
                KeyCode::Char('k') if !self.new_chat.open => {
                    if self.search.open {
                        return self.close_search();
                    }
                    self.open_search();
                    return Vec::new();
                }
                KeyCode::Char('f') if !self.new_chat.open => {
                    self.open_search();
                    return Vec::new();
                }
                KeyCode::Char('t') if !self.search.open => {
                    if self.new_chat.open {
                        self.close_new_chat();
                    } else {
                        self.open_new_chat();
                    }
                    return Vec::new();
                }
                KeyCode::Char('a')
                    if !self.search.open
                        && !self.new_chat.open
                        && self.thread.open_thread_id.is_none() =>
                {
                    self.open_attach_prompt();
                    return Vec::new();
                }
                _ => {}
            }
        }
        if self.search.open {
            return self.search_key(key);
        }
        if self.new_chat.open {
            return self.new_chat_key(key);
        }
        if self.thread.open_thread_id.is_some() {
            return self.thread_key(key);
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
        if self.vim
            && let Some(actions) = self.vim_pane_prefix(key)
        {
            return actions;
        }
        if !plain(key) {
            return Vec::new();
        }
        match (key.code, self.focus) {
            (KeyCode::Char('q'), _) => self.quit = true,
            (KeyCode::Char('r'), _) => return vec![Action::Reconnect],
            (KeyCode::Char('f'), _) => self.toggle_known_only(),
            (KeyCode::Char('c'), Focus::List | Focus::Messages) => self.open_new_chat(),
            (KeyCode::Char('/'), Focus::List | Focus::Messages) => self.open_search(),
            (KeyCode::Char('A'), Focus::List | Focus::Messages) => self.open_attach_prompt(),
            (KeyCode::Right | KeyCode::Char('l'), Focus::List) => {
                self.set_focus(Focus::Messages);
            }
            (KeyCode::Left | KeyCode::Char('h'), Focus::Messages) => {
                self.set_focus(Focus::List);
            }
            (KeyCode::Up | KeyCode::Char('k'), Focus::List) => {
                self.chat_cursor = self.chat_cursor.saturating_sub(1);
                return self.preview_selected_chat();
            }
            (KeyCode::Down | KeyCode::Char('j'), Focus::List) => {
                let last = self.visible_chats().len().saturating_sub(1);
                self.chat_cursor = (self.chat_cursor + 1).min(last);
                return self.preview_selected_chat();
            }
            (KeyCode::Enter, Focus::List) => return self.open_chat(self.chat_cursor),
            (KeyCode::Char('n'), Focus::Messages) => self.step_message_match(true),
            (KeyCode::Char('N'), Focus::Messages) => self.step_message_match(false),
            (KeyCode::Esc, Focus::Messages) if self.active_message_search.is_some() => {
                self.clear_message_search();
            }
            (KeyCode::Up | KeyCode::Char('k'), Focus::Messages) => {
                self.step_message_cursor(Toward::Top);
            }
            (KeyCode::Down | KeyCode::Char('j'), Focus::Messages) => {
                self.step_message_cursor(Toward::Bottom);
            }
            (KeyCode::End, Focus::Messages) => return self.jump_to_latest_or_bottom(),
            (KeyCode::Enter, Focus::Messages) => return self.open_attachment(0),
            (KeyCode::Char(digit @ '1'..='9'), Focus::Messages) => {
                // 1 opens the first.
                let index = (u32::from(digit) - u32::from('1')) as usize;
                return self.open_attachment(index);
            }
            (KeyCode::Char('e'), Focus::Messages) => self.copy_failed_send(),
            (KeyCode::Char('t'), Focus::Messages) => self.open_selected_thread(),
            (KeyCode::Char('g'), Focus::List | Focus::Messages) if self.vim => {
                self.pending_key = Some(PendingKey::G);
            }
            (KeyCode::Char('G'), Focus::List) if self.vim => {
                self.chat_cursor = self.visible_chats().len().saturating_sub(1);
                return self.preview_selected_chat();
            }
            (KeyCode::Char('G'), Focus::Messages) if self.vim => {
                return self.jump_to_latest_or_bottom();
            }
            (KeyCode::Char('i' | 'a'), Focus::List | Focus::Messages)
                if self.vim && self.compose_target().is_some() =>
            {
                self.enter_compose_insert();
            }
            _ => {}
        }
        Vec::new()
    }

    fn vim_pane_prefix(&mut self, key: KeyEvent) -> Option<Vec<Action>> {
        if self.pending_key == Some(PendingKey::G) {
            self.pending_key = None;
            if plain(key) && key.code == KeyCode::Char('g') {
                match self.focus {
                    Focus::List => {
                        self.chat_cursor = 0;
                        self.list_offset = 0;
                        return Some(self.preview_selected_chat());
                    }
                    Focus::Messages => self.jump_messages_top(),
                    Focus::Compose => {}
                }
            }
            return Some(Vec::new());
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match (key.code, self.focus) {
                (KeyCode::Char('d'), Focus::List) => {
                    self.scroll_list(Toward::Bottom, self.list_half_page());
                    return Some(self.preview_selected_chat());
                }
                (KeyCode::Char('u'), Focus::List) => {
                    self.scroll_list(Toward::Top, self.list_half_page());
                    return Some(self.preview_selected_chat());
                }
                (KeyCode::Char('d'), Focus::Messages) => {
                    self.scroll_messages(Toward::Bottom, self.messages_half_page());
                }
                (KeyCode::Char('u'), Focus::Messages) => {
                    self.scroll_messages(Toward::Top, self.messages_half_page());
                }
                _ => {}
            }
            return Some(Vec::new());
        }
        None
    }

    /// Opens whichever chat `chat_cursor` now highlights when it differs from `self.opened`,
    /// keeping focus on the chat list so moving through chats previews each one immediately.
    fn preview_selected_chat(&mut self) -> Vec<Action> {
        let Some(chat_id) = self.selected_chat_id() else {
            return Vec::new();
        };
        if self.opened == Some(chat_id) {
            return Vec::new();
        }
        self.initial_open_attempted = true;
        self.pending_direct_to = None;
        self.opened = Some(chat_id);
        vec![Action::OpenChat { chat_id }]
    }

    fn toggle_known_only(&mut self) {
        self.clear_vim_pending();
        let selected = self.selected_chat_id();
        self.known_only = !self.known_only;
        self.reanchor_chat_cursor(selected);
        if let Some(path) = &self.ui_state_path {
            let _ = UiState {
                known_only: self.known_only,
            }
            .save(path);
        }
    }

    fn clear_message_search(&mut self) {
        self.active_message_search = None;
        self.message_search_match = None;
        self.pending_search_jump = None;
    }

    fn open_new_chat(&mut self) {
        self.clear_vim_pending();
        if self.read_only {
            self.status_hint = Some("read-only mode".to_owned());
            return;
        }
        self.close_thread();
        self.new_chat = NewChatState {
            open: true,
            ..NewChatState::default()
        };
    }

    fn close_new_chat(&mut self) {
        self.new_chat.open = false;
        self.new_chat.error = None;
    }

    fn new_chat_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.close_new_chat(),
            KeyCode::Up => {
                self.new_chat.cursor = self.new_chat.cursor.saturating_sub(1);
            }
            KeyCode::Char('p') if ctrl => {
                self.new_chat.cursor = self.new_chat.cursor.saturating_sub(1);
            }
            KeyCode::Down => {
                let last = self.new_chat_items().len().saturating_sub(1);
                self.new_chat.cursor = (self.new_chat.cursor + 1).min(last);
            }
            KeyCode::Char('n') if ctrl => {
                let last = self.new_chat_items().len().saturating_sub(1);
                self.new_chat.cursor = (self.new_chat.cursor + 1).min(last);
            }
            KeyCode::Enter => {
                if let Some(target) = self.new_chat_items().get(self.new_chat.cursor).cloned() {
                    return self.confirm_new_chat_target(target);
                }
                if !self.new_chat.input.text().trim().is_empty() {
                    self.new_chat.error = Some("Enter a phone number or email address".to_owned());
                }
            }
            _ => {
                if edit_single_line(&mut self.new_chat.input, key) {
                    self.new_chat.cursor = 0;
                    self.new_chat.offset = 0;
                    self.new_chat.error = None;
                }
            }
        }
        Vec::new()
    }

    fn confirm_new_chat_target(&mut self, target: NewChatTarget) -> Vec<Action> {
        self.close_new_chat();
        self.clear_message_search();
        self.pending_direct_to = None;
        match target {
            NewChatTarget::Existing(chat_id) => {
                let focus = if !self.read_only && self.link == LinkState::Connected {
                    Focus::Compose
                } else {
                    Focus::Messages
                };
                self.open_chat_id(chat_id, focus)
            }
            NewChatTarget::Direct(to) => {
                self.initial_open_attempted = true;
                self.opened = None;
                self.pending_direct_to = Some(to.clone());
                if !self.read_only && self.link == LinkState::Connected {
                    self.enter_compose_insert();
                } else {
                    self.focus = Focus::Messages;
                    self.clear_vim_pending();
                    self.insert_undo_saved = false;
                }
                vec![Action::StartDirect { to }]
            }
        }
    }

    fn open_search(&mut self) {
        self.clear_vim_pending();
        self.close_thread();
        if !self.search.open {
            self.search = SearchState {
                open: true,
                ..SearchState::default()
            };
        }
    }

    fn open_attach_prompt(&mut self) {
        self.clear_vim_pending();
        if self.read_only {
            self.set_notice_activity("read-only mode");
            return;
        }
        if self.compose_target().is_none() {
            return;
        }
        self.attach_prompt = AttachPromptState {
            open: true,
            ..AttachPromptState::default()
        };
    }

    fn request_clipboard_read(&mut self) {
        if self.read_only {
            self.set_notice_activity("read-only mode");
            return;
        }
        let Some(target) = self.compose_target() else {
            return;
        };
        self.attach_prompt.open = false;
        self.pending_clipboard_target = Some(target);
        self.set_notice_activity("reading clipboard…");
    }

    fn attach_prompt_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Esc => {
                self.attach_prompt.open = false;
            }
            _ if is_clipboard_paste_key(key) => {
                self.request_clipboard_read();
            }
            KeyCode::Tab => {
                let res = complete_path(self.attach_prompt.input.text(), self.home_dir.as_deref());
                self.attach_prompt.input.replace(&res.completed);
                self.attach_prompt.candidates = res.candidates;
                self.attach_prompt.error = None;
            }
            KeyCode::Enter => {
                let raw = self.attach_prompt.input.text();
                if raw.trim().is_empty() {
                    self.attach_prompt.error = Some("enter a file path".to_owned());
                    return Vec::new();
                }
                let path = normalize_path_input(raw, self.home_dir.as_deref());
                match inspect_attachment(&path) {
                    Ok(staged) => {
                        if let Some(target) = self.compose_target() {
                            self.staged_attachments.insert(target, staged);
                        }
                        self.attach_prompt.open = false;
                        self.enter_compose_insert();
                    }
                    Err(err) => {
                        self.attach_prompt.error = Some(err);
                    }
                }
            }
            _ => {
                if edit_single_line(&mut self.attach_prompt.input, key) {
                    self.attach_prompt.error = None;
                    self.attach_prompt.candidates.clear();
                }
            }
        }
        Vec::new()
    }

    fn close_search(&mut self) -> Vec<Action> {
        self.search.open = false;
        self.search.debounce_deadline = None;
        let was_searching = self.search.searching;
        self.search.searching = false;
        if was_searching {
            self.search.submitted_query = None;
            vec![Action::ClearSearch]
        } else {
            Vec::new()
        }
    }

    fn on_search_query_changed(&mut self, prev_trimmed: &str) -> Vec<Action> {
        let query = self.search.query.text().trim().to_owned();
        if query == prev_trimmed {
            return Vec::new();
        }
        self.search.cursor = 0;
        self.search.offset = 0;
        self.search.results.clear();
        self.search.error = None;
        self.search.local_fallback = false;
        if query.is_empty() {
            self.search.debounce_deadline = None;
            self.search.searching = false;
            self.search.submitted_query = None;
            return vec![Action::ClearSearch];
        }
        self.search.debounce_deadline = Some((self.mono_clock)() + SEARCH_DEBOUNCE);
        self.search.searching = false;
        self.search.submitted_query = None;
        Vec::new()
    }

    fn step_message_match(&mut self, forward: bool) {
        self.clear_vim_pending();
        let matches = self.message_search_matches();
        if matches.is_empty() {
            self.message_search_match = None;
            return;
        }
        let next = match (self.message_search_match, forward) {
            (None, true) => 0,
            (None, false) => matches.len() - 1,
            (Some(cur), true) => (cur + 1) % matches.len(),
            (Some(cur), false) => (cur + matches.len() - 1) % matches.len(),
        };
        self.message_search_match = Some(next);
        self.message_cursor = Some(matches[next]);
        self.reveal_cursor = true;
        self.scroll_anchor = None;
        self.pending_recenter = None;
        self.pending_jump_to_latest = None;
        self.center_cursor = false;
    }

    fn search_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return self.close_search(),
            KeyCode::Up => {
                self.search.cursor = self.search.cursor.saturating_sub(1);
            }
            KeyCode::Char('p') if ctrl => {
                self.search.cursor = self.search.cursor.saturating_sub(1);
            }
            KeyCode::Down => {
                let last = self.search_targets().len().saturating_sub(1);
                self.search.cursor = (self.search.cursor + 1).min(last);
            }
            KeyCode::Char('n') if ctrl => {
                let last = self.search_targets().len().saturating_sub(1);
                self.search.cursor = (self.search.cursor + 1).min(last);
            }
            KeyCode::Enter => {
                if let Some(&target) = self.search_targets().get(self.search.cursor) {
                    return self.open_search_target(target);
                }
                if self.search.debounce_deadline.is_some()
                    && !self.search.query.text().trim().is_empty()
                {
                    return self.dispatch_search_now();
                }
            }
            _ => {
                let prev_trimmed = self.search.query.text().trim().to_owned();
                if edit_single_line(&mut self.search.query, key) {
                    return self.on_search_query_changed(&prev_trimmed);
                }
            }
        }
        Vec::new()
    }

    fn open_search_target(&mut self, target: SearchTarget) -> Vec<Action> {
        match target {
            SearchTarget::Chat(chat_id) => {
                let mut actions = self.close_search();
                self.clear_message_search();
                let focus = if !self.read_only && self.link == LinkState::Connected {
                    Focus::Compose
                } else {
                    Focus::Messages
                };
                actions.extend(self.open_chat_id(chat_id, focus));
                actions
            }
            SearchTarget::Message(index) => {
                let Some(hit) = self.search.results.get(index).cloned() else {
                    return Vec::new();
                };
                let query = self
                    .search
                    .submitted_query
                    .clone()
                    .unwrap_or_else(|| self.search.query.text().trim().to_owned());
                let mut actions = self.close_search();
                self.active_message_search = (!query.is_empty()).then_some(query.clone());
                self.pending_search_jump = Some((hit.chat_id, hit.message_id, hit.at, query));
                if let Some(pos) = self
                    .visible_chats()
                    .iter()
                    .position(|chat| chat.id == hit.chat_id)
                {
                    self.chat_cursor = pos;
                }
                let loaded_in_open_chat = self.opened == Some(hit.chat_id)
                    && self.conversation.as_ref().is_some_and(|c| {
                        c.chat_id == hit.chat_id
                            && c.messages
                                .iter()
                                .any(|m| m.key == MessageKey::Row(hit.message_id))
                    });
                self.initial_open_attempted = true;
                self.pending_direct_to = None;
                self.opened = Some(hit.chat_id);
                self.focus = Focus::Messages;
                self.clear_vim_pending();
                self.insert_undo_saved = false;
                if loaded_in_open_chat {
                    self.pending_recenter = None;
                    self.apply_pending_search_jump();
                    return actions;
                }
                self.message_cursor = None;
                self.center_cursor = false;
                self.scroll_anchor = None;
                self.pending_recenter = None;
                self.pending_jump_to_latest = None;
                self.newer_asked = None;
                self.older_asked = None;
                actions.push(Action::OpenChatAt {
                    chat_id: hit.chat_id,
                    message_id: hit.message_id,
                    at: hit.at,
                });
                actions
            }
        }
    }

    fn compose_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if is_clipboard_paste_key(key) {
            self.request_clipboard_read();
            return Vec::new();
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('x') {
            if let Some(target) = self.compose_target() {
                self.staged_attachments.remove(&target);
            }
            return Vec::new();
        }
        if self.vim && self.vim_mode == VimMode::Normal {
            return self.compose_normal_key(key);
        }
        let newline_enter = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT);
        if key.code == KeyCode::Esc {
            if self.vim
                && let Some(draft) = self.compose_draft()
            {
                draft.clamp_normal();
                self.vim_mode = VimMode::Normal;
                self.clear_vim_pending();
                self.insert_undo_saved = false;
            } else {
                self.set_focus(Focus::Messages);
            }
        } else if key.code == KeyCode::Enter && !newline_enter {
            self.clear_vim_pending();
            self.insert_undo_saved = false;
            return self.send();
        } else if self.compose_target().is_some() {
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
        let newline_enter = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT);
        if key.code == KeyCode::Esc {
            self.set_focus(Focus::Messages);
            return Vec::new();
        }
        if key.code == KeyCode::Enter {
            if !newline_enter {
                self.clear_vim_pending();
                self.insert_undo_saved = false;
                return self.send();
            }
            return Vec::new();
        }
        if !plain(key) || self.compose_target().is_none() {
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

    /// The conversation whose draft the compose line edits and sends: the real chat last opened
    /// (even while its messages are on their way), or the active virtual direct conversation.
    /// `None` while the line is disabled (nothing open, read-only, or the session cannot send):
    /// render shows a hint in place of the draft then, and an edit would change text the user
    /// cannot see.
    pub(crate) fn compose_target(&self) -> Option<ComposeTarget> {
        if self.read_only {
            return None;
        }
        if let Some(chat_id) = self.opened {
            // `can_send` is the session's, the same for every chat, so the view still shown answers
            // for the chat on its way; before the first view, the link does.
            let can_send = self
                .conversation
                .as_ref()
                .map_or(self.link == LinkState::Connected, |conversation| {
                    conversation.can_send
                });
            return can_send.then_some(ComposeTarget::Chat(chat_id));
        }
        self.direct
            .as_ref()
            .filter(|direct| direct.can_send)
            .map(|direct| ComposeTarget::Direct(direct.to.clone()))
    }

    /// The compose line's draft, made when first wanted.
    fn compose_draft(&mut self) -> Option<&mut Draft> {
        match self.compose_target()? {
            ComposeTarget::Chat(chat_id) => Some(self.drafts.entry(chat_id).or_default()),
            ComposeTarget::Direct(to) => Some(self.direct_drafts.entry(to).or_default()),
        }
    }

    /// Sends the compose line's staged attachment (with optional caption) or plain draft text,
    /// unless nothing is staged/typed or the line is disabled.
    fn send(&mut self) -> Vec<Action> {
        match self.compose_target() {
            Some(ComposeTarget::Chat(chat_id)) => {
                // The session sends to the chat it has open. The opened chat's messages showing is
                // the sign that it has: one that had left the session's list is never opened, and
                // the chat before it stays open.
                let shown = self
                    .conversation
                    .as_ref()
                    .map(|conversation| conversation.chat_id);
                let has_newer = self
                    .conversation
                    .as_ref()
                    .is_some_and(|conversation| conversation.has_newer);
                if Some(chat_id) != shown {
                    return Vec::new();
                }
                let target = ComposeTarget::Chat(chat_id);
                let action = if let Some(staged) = self.staged_attachments.remove(&target) {
                    let text = self
                        .drafts
                        .get_mut(&chat_id)
                        .map(Draft::take)
                        .filter(|t| !t.trim().is_empty());
                    self.record_pending_sent_attachment(target, staged.name, staged.path.clone());
                    Action::SendAttachment {
                        path: staged.path,
                        text,
                    }
                } else {
                    let Some(draft) = self
                        .drafts
                        .get_mut(&chat_id)
                        .filter(|draft| !draft.text().trim().is_empty())
                    else {
                        return Vec::new();
                    };
                    Action::SendText { text: draft.take() }
                };
                // The message shows at once at the bottom, as sending.
                self.scroll_from_bottom = 0;
                self.scroll_anchor = None;
                if has_newer {
                    self.pending_search_jump = None;
                    self.pending_recenter = None;
                    self.pending_jump_to_latest = shown;
                    self.center_cursor = false;
                    self.newer_asked = None;
                }
                vec![action]
            }
            Some(ComposeTarget::Direct(to)) => {
                if self.direct.as_ref().is_none_or(|direct| direct.to != to) {
                    return Vec::new();
                }
                let target = ComposeTarget::Direct(to.clone());
                let action = if let Some(staged) = self.staged_attachments.remove(&target) {
                    let text = self
                        .direct_drafts
                        .get_mut(&to)
                        .map(Draft::take)
                        .filter(|t| !t.trim().is_empty());
                    self.record_pending_sent_attachment(target, staged.name, staged.path.clone());
                    Action::SendAttachment {
                        path: staged.path,
                        text,
                    }
                } else {
                    let Some(draft) = self
                        .direct_drafts
                        .get_mut(&to)
                        .filter(|draft| !draft.text().trim().is_empty())
                    else {
                        return Vec::new();
                    };
                    Action::SendText { text: draft.take() }
                };
                self.scroll_from_bottom = 0;
                self.scroll_anchor = None;
                vec![action]
            }
            None => Vec::new(),
        }
    }

    fn paste(&mut self, text: &str) -> Vec<Action> {
        self.status_hint = None;
        if text.is_empty() {
            return Vec::new();
        }
        if self.attach_prompt.open {
            self.attach_prompt.input.insert(&single_line_paste(text));
            self.attach_prompt.error = None;
            self.attach_prompt.candidates.clear();
            return Vec::new();
        }
        if self.search.open {
            let prev_trimmed = self.search.query.text().trim().to_owned();
            self.search.query.insert(&single_line_paste(text));
            return self.on_search_query_changed(&prev_trimmed);
        }
        if self.new_chat.open {
            self.new_chat.input.insert(&single_line_paste(text));
            self.new_chat.cursor = 0;
            self.new_chat.offset = 0;
            self.new_chat.error = None;
            return Vec::new();
        }
        if self.thread.open_thread_id.is_some() {
            return Vec::new();
        }
        let save_undo = self.vim && !self.insert_undo_saved;
        let Some(draft) = self.compose_draft() else {
            return Vec::new();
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
        Vec::new()
    }

    fn open_chat(&mut self, index: usize) -> Vec<Action> {
        let Some(chat_id) = self.visible_chats().get(index).map(|chat| chat.id) else {
            return Vec::new();
        };
        self.chat_cursor = index;
        // Whether the chat can send comes only with its messages, so the link and the read-only
        // flag decide now. A chat that cannot take a message opens for reading.
        let focus = if !self.read_only && self.link == LinkState::Connected {
            Focus::Compose
        } else {
            Focus::Messages
        };
        self.open_chat_id(chat_id, focus)
    }

    fn open_chat_id(&mut self, chat_id: i64, focus: Focus) -> Vec<Action> {
        if let Some(index) = self
            .visible_chats()
            .iter()
            .position(|chat| chat.id == chat_id)
        {
            self.chat_cursor = index;
        }
        let already_open = self.opened == Some(chat_id);
        self.initial_open_attempted = true;
        self.pending_direct_to = None;
        self.opened = Some(chat_id);
        if focus == Focus::Compose {
            self.enter_compose_insert();
        } else {
            self.focus = focus;
            self.clear_vim_pending();
            self.insert_undo_saved = false;
        }
        if already_open {
            if self
                .conversation
                .as_ref()
                .is_some_and(|c| c.chat_id == chat_id && c.has_newer)
            {
                return self.jump_to_latest();
            }
            Vec::new()
        } else {
            vec![Action::OpenChat { chat_id }]
        }
    }

    /// Steps to the next or previous visible chat relative to the currently opened chat (or
    /// `chat_cursor` when none is open), clamping at the ends of `visible_chats()`.
    fn step_chat(&mut self, toward: Toward) -> Vec<Action> {
        self.clear_vim_pending();
        let visible: Vec<i64> = self
            .visible_chats()
            .into_iter()
            .map(|chat| chat.id)
            .collect();
        let Some(last) = visible.len().checked_sub(1) else {
            return Vec::new();
        };
        let current = self
            .opened
            .and_then(|id| visible.iter().position(|&cid| cid == id))
            .unwrap_or(self.chat_cursor.min(last));
        let target = match toward {
            Toward::Top => current.saturating_sub(1),
            Toward::Bottom => (current + 1).min(last),
        };
        if self.opened == Some(visible[target]) {
            self.chat_cursor = target;
            return Vec::new();
        }
        self.open_chat(target)
    }

    fn active_messages(&self) -> Option<&[MessageView]> {
        self.conversation
            .as_ref()
            .map(|conversation| conversation.messages.as_slice())
            .or_else(|| {
                self.direct
                    .as_ref()
                    .map(|direct| direct.messages.as_slice())
            })
    }

    fn jump_messages_top(&mut self) {
        let Some(messages) = self.active_messages() else {
            return;
        };
        if messages.is_empty() {
            return;
        }
        self.message_cursor = Some(0);
        self.scroll_from_bottom = u16::MAX;
        self.reveal_cursor = true;
        self.scroll_anchor = None;
        self.pending_recenter = None;
        self.pending_jump_to_latest = None;
        self.center_cursor = false;
        self.sync_search_match_to_cursor();
    }

    fn jump_to_latest(&mut self) -> Vec<Action> {
        self.scroll_from_bottom = 0;
        self.scroll_anchor = None;
        self.message_cursor = None;
        self.center_cursor = false;
        self.pending_search_jump = None;
        self.pending_recenter = None;
        self.pending_jump_to_latest = self
            .conversation
            .as_ref()
            .map(|conversation| conversation.chat_id)
            .or(self.opened);
        self.newer_asked = None;
        vec![Action::JumpToLatest]
    }

    fn jump_to_latest_or_bottom(&mut self) -> Vec<Action> {
        if self
            .conversation
            .as_ref()
            .is_some_and(|conversation| conversation.has_newer)
        {
            return self.jump_to_latest();
        }
        self.jump_messages_bottom();
        Vec::new()
    }

    fn jump_messages_bottom(&mut self) {
        let Some(last) = self
            .active_messages()
            .and_then(|messages| messages.len().checked_sub(1))
        else {
            return;
        };
        self.message_cursor = Some(last);
        self.scroll_from_bottom = 0;
        self.reveal_cursor = true;
        self.scroll_anchor = None;
        self.pending_recenter = None;
        self.pending_jump_to_latest = None;
        self.center_cursor = false;
        self.sync_search_match_to_cursor();
    }

    fn step_message_cursor(&mut self, toward: Toward) {
        let Some(last) = self
            .active_messages()
            .and_then(|messages| messages.len().checked_sub(1))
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
        self.pending_recenter = None;
        self.pending_jump_to_latest = None;
        self.center_cursor = false;
        self.sync_search_match_to_cursor();
    }

    fn sync_search_match_to_cursor(&mut self) {
        if let Some(cursor) = self.message_cursor
            && let Some(pos) = self
                .message_search_matches()
                .iter()
                .position(|&idx| idx == cursor)
        {
            self.message_search_match = Some(pos);
        }
    }

    fn selected(&self) -> Option<&MessageView> {
        self.active_messages()?.get(self.message_cursor?)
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
            // Only stored rows from imsg have remote attachment paths that can be opened or
            // previewed.
            Some(MessageView {
                key: MessageKey::Row(message_id),
                attachments,
                ..
            }) if index < attachments.len() => self.activate_attachment(*message_id, index),
            _ => Vec::new(),
        }
    }

    fn open_selected_thread(&mut self) {
        let Some(msg) = self.selected() else {
            return;
        };
        let Some(thread_id) = msg.thread_id.clone() else {
            return;
        };
        let key = msg.key;
        self.open_thread(thread_id, Some(key));
    }

    fn thread_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if self.vim && self.pending_key == Some(PendingKey::G) {
            self.pending_key = None;
            if plain(key) && key.code == KeyCode::Char('g') {
                self.jump_thread_top();
            }
            return Vec::new();
        }
        if self.vim && key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('u') => self.scroll_thread(Toward::Top, self.thread_half_page()),
                KeyCode::Char('d') => self.scroll_thread(Toward::Bottom, self.thread_half_page()),
                _ => {}
            }
            return Vec::new();
        }
        if !plain(key) {
            return Vec::new();
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('t') => self.close_thread(),
            KeyCode::Up | KeyCode::Char('k') => self.step_thread_cursor(Toward::Top),
            KeyCode::Down | KeyCode::Char('j') => self.step_thread_cursor(Toward::Bottom),
            KeyCode::PageUp => self.scroll_thread(Toward::Top, self.thread_page()),
            KeyCode::PageDown => self.scroll_thread(Toward::Bottom, self.thread_page()),
            KeyCode::Home => self.jump_thread_top(),
            KeyCode::End => self.jump_thread_bottom(),
            KeyCode::Char('g') if self.vim => self.pending_key = Some(PendingKey::G),
            KeyCode::Char('G') if self.vim => self.jump_thread_bottom(),
            KeyCode::Enter => return self.open_thread_attachment(0),
            KeyCode::Char(digit @ '1'..='9') => {
                let index = (u32::from(digit) - u32::from('1')) as usize;
                return self.open_thread_attachment(index);
            }
            _ => {}
        }
        Vec::new()
    }

    fn step_thread_cursor(&mut self, toward: Toward) {
        let Some(last) = self.thread_projected_len().checked_sub(1) else {
            return;
        };
        self.thread.cursor = match toward {
            Toward::Top => self.thread.cursor.saturating_sub(1),
            Toward::Bottom => (self.thread.cursor + 1).min(last),
        };
        self.thread.reveal_cursor = true;
        self.thread.scroll_anchor = None;
    }

    fn jump_thread_top(&mut self) {
        if self.thread_projected_len() == 0 {
            return;
        }
        self.thread.cursor = 0;
        self.thread.scroll_from_bottom = usize::MAX;
        self.thread.scroll_anchor = None;
        self.thread.reveal_cursor = false;
    }

    fn jump_thread_bottom(&mut self) {
        let Some(last) = self.thread_projected_len().checked_sub(1) else {
            return;
        };
        self.thread.cursor = last;
        self.thread.scroll_from_bottom = 0;
        self.thread.scroll_anchor = None;
        self.thread.reveal_cursor = false;
    }

    fn scroll_thread(&mut self, toward: Toward, rows: usize) {
        self.thread.scroll_anchor = None;
        self.thread.reveal_cursor = false;
        self.thread.scroll_from_bottom = match toward {
            Toward::Top => self.thread.scroll_from_bottom.saturating_add(rows),
            Toward::Bottom => self.thread.scroll_from_bottom.saturating_sub(rows),
        };
    }

    fn thread_page(&self) -> usize {
        usize::from(self.areas.thread_inner.height)
            .saturating_sub(1)
            .max(1)
    }

    fn thread_half_page(&self) -> usize {
        (usize::from(self.areas.thread_inner.height) / 2).max(1)
    }

    fn open_thread_attachment(&self, index: usize) -> Vec<Action> {
        match self.selected_thread_message() {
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
        let target = match (&self.conversation, &self.direct) {
            (Some(conversation), _) => {
                if self.compose_target() != Some(ComposeTarget::Chat(conversation.chat_id)) {
                    return;
                }
                ComposeTarget::Chat(conversation.chat_id)
            }
            (None, Some(direct)) => {
                if self.compose_target() != Some(ComposeTarget::Direct(direct.to.clone())) {
                    return;
                }
                ComposeTarget::Direct(direct.to.clone())
            }
            (None, None) => return,
        };
        let Some(MessageView {
            key,
            body: Body::Text(text),
            attachments,
            send_state: Some(SendState::NotSent | SendState::MaybeSent),
            ..
        }) = self.selected()
        else {
            return;
        };
        let key = *key;
        let text = text.clone();
        let has_attachments = !attachments.is_empty();
        if !text.trim().is_empty() {
            let save_undo = self.vim;
            let draft = match &target {
                ComposeTarget::Chat(chat_id) => self.drafts.entry(*chat_id).or_default(),
                ComposeTarget::Direct(to) => self.direct_drafts.entry(to.clone()).or_default(),
            };
            if save_undo {
                draft.save_undo();
            }
            let copy = if draft.text().trim().is_empty() {
                text
            } else {
                format!("{}\n{text}", draft.text())
            };
            draft.replace(&copy);
        }
        if has_attachments
            && let MessageKey::Local(local) = key
            && let Some(path) = self.sent_attachment_paths.get(&local).cloned()
        {
            match inspect_attachment(&path) {
                Ok(staged) => {
                    self.staged_attachments.insert(target, staged);
                }
                Err(err) => {
                    self.set_notice_activity(format!("cannot re-attach: {err}"));
                }
            }
        }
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
        self.pending_recenter = None;
        self.pending_jump_to_latest = None;
        self.reveal_loading_older = false;
        self.reveal_loading_newer = false;
        self.center_cursor = false;
        // Drawing clamps the scroll to the conversation's height.
        self.scroll_from_bottom = match toward {
            Toward::Top => self.scroll_from_bottom.saturating_add(rows),
            Toward::Bottom => self.scroll_from_bottom.saturating_sub(rows),
        };
    }

    fn scroll_list(&mut self, toward: Toward, rows: usize) {
        // The list keeps its cursor on screen, so the cursor moves with the rows under it.
        let visible_len = self.visible_chats().len();
        let last = visible_len.saturating_sub(1);
        let last_offset = visible_len.saturating_sub(self.areas.chat_rows.len());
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

    fn wheel(&mut self, at: Position, toward: Toward) {
        if self.attach_prompt.open {
            return;
        }
        if self.search.open {
            if self
                .areas
                .search_overlay
                .is_some_and(|rect| rect.contains(at))
            {
                let last = self.search_targets().len().saturating_sub(1);
                self.search.cursor = match toward {
                    Toward::Top => self.search.cursor.saturating_sub(1),
                    Toward::Bottom => (self.search.cursor + 1).min(last),
                };
            }
            return;
        }
        if self.new_chat.open {
            if self
                .areas
                .new_chat_overlay
                .is_some_and(|rect| rect.contains(at))
            {
                let last = self.new_chat_items().len().saturating_sub(1);
                self.new_chat.cursor = match toward {
                    Toward::Top => self.new_chat.cursor.saturating_sub(1),
                    Toward::Bottom => (self.new_chat.cursor + 1).min(last),
                };
            }
            return;
        }
        if self.thread.open_thread_id.is_some() {
            if self.areas.thread_overlay.contains(at) {
                self.scroll_thread(toward, usize::from(WHEEL_ROWS));
            }
            return;
        }
        if self.areas.list.contains(at) {
            self.scroll_list(toward, usize::from(WHEEL_ROWS));
        } else if self.areas.messages.contains(at) {
            self.scroll_messages(toward, WHEEL_ROWS);
        }
    }

    fn click(&mut self, at: Position) -> Vec<Action> {
        self.status_hint = None;
        let hit = |rect: &Rect| rect.contains(at);
        if self.attach_prompt.open {
            if !self
                .areas
                .attach_overlay
                .is_some_and(|rect| rect.contains(at))
            {
                self.attach_prompt.open = false;
            }
            return Vec::new();
        }
        if self.search.open {
            if let Some(&(_, target)) = self.areas.search_rows.iter().find(|(rect, _)| hit(rect)) {
                return self.open_search_target(target);
            }
            if !self
                .areas
                .search_overlay
                .is_some_and(|rect| rect.contains(at))
            {
                return self.close_search();
            }
            return Vec::new();
        }
        if self.new_chat.open {
            if let Some((_, target)) = self
                .areas
                .new_chat_rows
                .iter()
                .find(|(rect, _)| hit(rect))
                .cloned()
            {
                return self.confirm_new_chat_target(target);
            }
            if !self
                .areas
                .new_chat_overlay
                .is_some_and(|rect| rect.contains(at))
            {
                self.close_new_chat();
            }
            return Vec::new();
        }
        if self.thread.open_thread_id.is_some() {
            return self.thread_click(at);
        }
        if let Some(&(_, chat_id)) = self.areas.chat_rows.iter().find(|(rect, _)| hit(rect)) {
            let index = self
                .visible_chats()
                .iter()
                .position(|chat| chat.id == chat_id);
            return index.map_or_else(Vec::new, |index| self.open_chat(index));
        }
        if hit(&self.areas.compose) {
            self.enter_compose_insert();
            return Vec::new();
        }
        if let Some((_, thread_id, index)) = self
            .areas
            .thread_triggers
            .iter()
            .find(|(rect, ..)| hit(rect))
            .cloned()
            && let Some(key) = self
                .active_messages()
                .and_then(|messages| messages.get(index))
                .map(|msg| msg.key)
        {
            self.select_clicked_message(index);
            self.open_thread(thread_id, Some(key));
            return Vec::new();
        }
        if let Some(&(_, index)) = self.areas.message_rows.iter().find(|(rect, _)| hit(rect))
            && self
                .active_messages()
                .is_some_and(|messages| index < messages.len())
        {
            // What was clicked is on screen already: revealing it could move the view under the
            // pointer.
            self.select_clicked_message(index);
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

    fn select_clicked_message(&mut self, index: usize) {
        self.message_cursor = Some(index);
        self.pending_recenter = None;
        self.pending_jump_to_latest = None;
        self.center_cursor = false;
        self.sync_search_match_to_cursor();
        self.set_focus(Focus::Messages);
    }

    fn thread_click(&mut self, at: Position) -> Vec<Action> {
        let hit = |rect: &Rect| rect.contains(at);
        if !self.areas.thread_overlay.contains(at) {
            self.close_thread();
            return Vec::new();
        }
        if let Some(&(_, index)) = self.areas.thread_rows.iter().find(|(rect, _)| hit(rect))
            && index < self.thread_projected_len()
        {
            self.thread.cursor = index;
            self.thread.reveal_cursor = false;
        }
        if let Some(&(_, message_id, index)) =
            self.areas.thread_photos.iter().find(|(rect, ..)| hit(rect))
        {
            return vec![Action::OpenAttachment { message_id, index }];
        }
        self.areas
            .thread_placeholders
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

/// Clipboard image paste uses Ctrl-V on Unix/local terminals and Alt-V as an alternative on
/// Windows terminals where Ctrl-V inserts or pastes text.
fn is_clipboard_paste_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('v')
        && matches!(key.modifiers, KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Applies single-line text editing keys to `draft`; returns true when the text changed.
fn edit_single_line(draft: &mut Draft, key: KeyEvent) -> bool {
    let before = draft.text().to_owned();
    match key.code {
        KeyCode::Char(c) if plain(key) => draft.insert(c.encode_utf8(&mut [0; 4])),
        KeyCode::Backspace => draft.backspace(),
        KeyCode::Delete => draft.delete(),
        KeyCode::Left => draft.left(),
        KeyCode::Right => draft.right(),
        KeyCode::Home => draft.home(),
        KeyCode::End => draft.end(),
        _ => {}
    }
    draft.text() != before
}

/// Collapses pasted line breaks and tabs to spaces for single-line modal inputs.
fn single_line_paste(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ")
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
    use crate::app::{App, ComposeTarget, Focus, PendingKey, VimMode};
    use crate::compose::Draft;
    use crate::test_support::{
        app, app_with_images, chat, conversation, draw, finish_decodes, finish_jobs, message, mine,
        now, photo, screen,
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
        for (code, cursor, expected) in [
            (KeyCode::Down, 1, vec![Action::OpenChat { chat_id: 2 }]),
            (KeyCode::Char('j'), 2, vec![Action::OpenChat { chat_id: 3 }]),
            (KeyCode::Down, 2, vec![]),
            (KeyCode::Up, 1, vec![Action::OpenChat { chat_id: 2 }]),
            (KeyCode::Char('k'), 0, vec![Action::OpenChat { chat_id: 1 }]),
            (KeyCode::Up, 0, vec![]),
        ] {
            assert_eq!(press(&mut app, code), expected, "{code:?}");
            assert_eq!(app.chat_cursor, cursor, "{code:?}");
            assert_eq!(app.focus, Focus::List, "{code:?}");
        }
        let mut empty = App::new(false, true);
        assert_eq!(press(&mut empty, KeyCode::Down), []);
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
            assert_eq!(
                press(&mut app, KeyCode::Down),
                [Action::OpenChat { chat_id: 2 }]
            );
            // Already opened by moving the cursor; Enter focuses Compose/Messages without reloading.
            assert_eq!(press(&mut app, KeyCode::Enter), []);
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
            with(KeyCode::Enter, KeyModifiers::SHIFT),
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
        assert_eq!(
            press(&mut app, KeyCode::Down),
            [Action::OpenChat { chat_id: 2 }]
        );
        assert_eq!(press(&mut app, KeyCode::Enter), []);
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
        // Held with Ctrl or Alt, an unbound letter types nothing; with Shift it types.
        app.on_input(&with(KeyCode::Char('z'), KeyModifiers::CONTROL));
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
        assert_eq!(App::new(false, true).after_draw(), []);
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
        assert_eq!(app.visible_decode_jobs(), []);
        assert_eq!(app.take_kitty_deletes(), None);
        assert!(!app.take_clear_screen());

        // FocusLost -> FocusGained with no new transmits does 0 deletes and 0 re-decodes.
        assert_eq!(app.on_input(&Event::FocusLost), []);
        assert!(!app.terminal_focused());
        assert_eq!(app.on_input(&Event::FocusGained), []);
        assert!(app.terminal_focused());
        assert_eq!(app.visible_decode_jobs(), []);
        assert_eq!(app.take_kitty_deletes(), None);
        assert!(!app.take_clear_screen());

        // Resize without width change does 0 deletes and 0 re-decodes.
        assert_eq!(app.on_input(&Event::Resize(100, 26)), []);
        draw(&mut app, 100, 26);
        assert_eq!(app.visible_decode_jobs(), []);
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
        let jobs = app.visible_decode_jobs();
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
            assert_eq!(app.visible_decode_jobs().len(), 2, "{focus:?}");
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
    fn h_l_and_left_right_switch_between_list_and_messages_always() {
        for vim in [false, true] {
            let mut app = connected();
            app.vim = vim;
            open(&mut app, 1, lines(1..=3));

            // Left/Right in Compose still move the draft cursor, never switch panes.
            typed(&mut app, "ab");
            assert_eq!(app.drafts[&1].cursor(), 2);
            press(&mut app, KeyCode::Left);
            assert_eq!((app.focus, app.drafts[&1].cursor()), (Focus::Compose, 1));
            press(&mut app, KeyCode::Right);
            assert_eq!((app.focus, app.drafts[&1].cursor()), (Focus::Compose, 2));

            // List -> Messages via Right and l; Messages -> List via Left and h.
            app.focus = Focus::List;
            press(&mut app, KeyCode::Left);
            assert_eq!(app.focus, Focus::List);
            press(&mut app, KeyCode::Char('h'));
            assert_eq!(app.focus, Focus::List);

            press(&mut app, KeyCode::Right);
            assert_eq!(app.focus, Focus::Messages);
            press(&mut app, KeyCode::Right);
            assert_eq!(app.focus, Focus::Messages);
            press(&mut app, KeyCode::Char('l'));
            assert_eq!(app.focus, Focus::Messages);

            press(&mut app, KeyCode::Left);
            assert_eq!(app.focus, Focus::List);
            press(&mut app, KeyCode::Char('l'));
            assert_eq!(app.focus, Focus::Messages);
            press(&mut app, KeyCode::Char('h'));
            assert_eq!(app.focus, Focus::List);

            // Left/Right inside unified Search move the search input cursor, not pane focus.
            press(&mut app, KeyCode::Char('/'));
            typed(&mut app, "hi");
            assert_eq!(app.search.query.cursor(), 2);
            press(&mut app, KeyCode::Left);
            assert_eq!(app.search.query.cursor(), 1);
            press(&mut app, KeyCode::Right);
            assert_eq!(app.search.query.cursor(), 2);
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.focus, Focus::List);
        }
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
        assert_eq!(
            press(&mut app, KeyCode::Char('G')),
            [Action::OpenChat { chat_id: 25 }]
        );
        assert_eq!(app.chat_cursor, 24);
        assert_eq!(typed(&mut app, "gg"), [Action::OpenChat { chat_id: 1 }]);
        assert_eq!(app.chat_cursor, 0);
        assert_eq!(app.list_offset, 0);
        let down_actions = app.on_input(&with(KeyCode::Char('d'), KeyModifiers::CONTROL));
        let after_down = app.chat_cursor;
        assert!(after_down > 0);
        assert_eq!(
            down_actions,
            [Action::OpenChat {
                chat_id: i64::try_from(after_down + 1).unwrap()
            }]
        );
        assert_eq!(
            app.on_input(&with(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            [Action::OpenChat { chat_id: 1 }]
        );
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

    std::thread_local! {
        static TEST_MONO: std::cell::Cell<std::time::Instant> =
            std::cell::Cell::new(std::time::Instant::now());
    }

    fn fake_mono_now() -> std::time::Instant {
        TEST_MONO.with(std::cell::Cell::get)
    }

    fn reset_mono() {
        TEST_MONO.with(|cell| cell.set(std::time::Instant::now()));
    }

    fn advance_mono(delta: Duration) {
        TEST_MONO.with(|cell| cell.set(cell.get() + delta));
    }

    #[test]
    fn unified_search_triggers_instant_chats_debounce_and_chat_open() {
        use crate::app::{SEARCH_DEBOUNCE, SearchTarget};

        reset_mono();
        let ctrl_k = with(KeyCode::Char('k'), KeyModifiers::CONTROL);
        let ctrl_f = with(KeyCode::Char('f'), KeyModifiers::CONTROL);
        let ctrl_n = with(KeyCode::Char('n'), KeyModifiers::CONTROL);
        let ctrl_p = with(KeyCode::Char('p'), KeyModifiers::CONTROL);
        let ctrl_c = with(KeyCode::Char('c'), KeyModifiers::CONTROL);

        let mut app = connected();
        app.mono_clock = fake_mono_now;
        let mut alex = chat(1, "Avery Example");
        alex.search_terms = "+15555550101 Avery Example".to_owned();
        let mut casey = chat(3, "Casey Example");
        casey.search_terms = "+15555550103 Casey Example".to_owned();
        app.on_session(SessionEvent::Chats(vec![alex, chat(2, "Book Club"), casey]));
        open(&mut app, 1, vec![message(10, "hello")]);
        typed(&mut app, "keep draft");
        assert_eq!(app.focus, Focus::Compose);

        // '/' in Compose types into draft rather than opening Search.
        typed(&mut app, "/");
        assert!(!app.search.open);
        assert_eq!(draft(&app, 1), "keep draft/");

        // Ctrl-K opens unified Search from Compose; empty query lists all chats with no timer.
        assert_eq!(app.on_input(&ctrl_k), []);
        assert!(app.search.open);
        assert_eq!(app.next_timeout(), None);
        assert_eq!(app.search_targets().len(), 3);

        // Typing filters chats immediately (case-insensitively across title & search_terms) and
        // schedules a 250ms debounce timer without emitting RPC yet.
        assert_eq!(typed(&mut app, "EXAMP"), []);
        assert_eq!(draft(&app, 1), "keep draft/");
        assert_eq!(
            app.search_targets(),
            [SearchTarget::Chat(1), SearchTarget::Chat(3)]
        );
        assert_eq!(app.next_timeout(), Some(SEARCH_DEBOUNCE));
        assert_eq!(app.on_tick(), []);

        // Trailing whitespace does not reset results or reschedule debounce.
        advance_mono(Duration::from_millis(100));
        assert_eq!(app.next_timeout(), Some(Duration::from_millis(150)));
        assert_eq!(typed(&mut app, " "), []);
        assert_eq!(app.next_timeout(), Some(Duration::from_millis(150)));

        // Down / Ctrl-N / Up / Ctrl-P move and clamp selection; Enter opens selected chat and
        // clears any active_message_search.
        app.active_message_search = Some("stale".to_owned());
        assert_eq!(press(&mut app, KeyCode::Down), []);
        assert_eq!(app.search.cursor, 1);
        assert_eq!(app.on_input(&ctrl_n), []);
        assert_eq!(app.search.cursor, 1);
        assert_eq!(app.on_input(&ctrl_p), []);
        assert_eq!(app.search.cursor, 0);
        assert_eq!(press(&mut app, KeyCode::Down), []);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChat { chat_id: 3 }]
        );
        assert!(!app.search.open);
        assert_eq!(app.opened, Some(3));
        assert_eq!(app.active_message_search, None);
        assert_eq!(app.next_timeout(), None);

        // Paste goes into Search query (NOT compose), Backspace to empty emits ClearSearch and
        // cancels debounce.
        assert_eq!(app.on_input(&ctrl_f), []);
        assert!(app.search.open);
        assert_eq!(paste(&mut app, "5550101\n"), []);
        assert_eq!(app.search.query.text(), "5550101 ");
        assert_eq!(draft(&app, 3), "");
        assert_eq!(app.search_targets(), [SearchTarget::Chat(1)]);
        assert_eq!(app.next_timeout(), Some(SEARCH_DEBOUNCE));
        // Clear query back to empty.
        for _ in 0..8 {
            let _ = press(&mut app, KeyCode::Backspace);
        }
        assert_eq!(app.search.query.text(), "");
        assert_eq!(app.next_timeout(), None);
        assert_eq!(app.search_targets().len(), 3);

        // Ctrl-K toggles Search closed when already open; Ctrl-F while open is a no-op.
        assert_eq!(app.on_input(&ctrl_f), []);
        assert!(app.search.open);
        assert_eq!(app.on_input(&ctrl_k), []);
        assert!(!app.search.open);

        // '/' opens Search in both List and Messages.
        app.focus = Focus::List;
        assert_eq!(press(&mut app, KeyCode::Char('/')), []);
        assert!(app.search.open);
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert!(!app.search.open);

        app.focus = Focus::Messages;
        assert_eq!(press(&mut app, KeyCode::Char('/')), []);
        assert!(app.search.open);

        // set_chats shrinking while Search is open safely re-clamps selection.
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.search.cursor, 2);
        app.on_session(SessionEvent::Chats(vec![chat(1, "Avery Example")]));
        assert_eq!(app.search.cursor, 0);

        // Ctrl-C still quits while Search is open.
        assert_eq!(app.on_input(&ctrl_c), []);
        assert!(app.should_quit());
    }

    #[test]
    fn unified_search_debounce_and_cancel_behavior() {
        use crate::app::SEARCH_DEBOUNCE;
        use crate::test_support::search_hit;

        reset_mono();
        let ctrl_f = with(KeyCode::Char('f'), KeyModifiers::CONTROL);
        let ctrl_k = with(KeyCode::Char('k'), KeyModifiers::CONTROL);

        let mut app = connected();
        app.mono_clock = fake_mono_now;

        // Open Search, type query with no chat matches; Enter before 250ms dispatches immediately!
        assert_eq!(app.on_input(&ctrl_f), []);
        assert_eq!(typed(&mut app, "dinner"), []);
        assert_eq!(app.search_targets(), []);
        assert_eq!(app.next_timeout(), Some(SEARCH_DEBOUNCE));
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SearchMessages {
                query: "dinner".to_owned(),
                chat_id: None,
            }]
        );
        assert!(app.search.searching);
        assert_eq!(app.next_timeout(), None);

        // Esc during in-flight search cancels RPC, clears submitted_query, and ignores late reply.
        assert_eq!(press(&mut app, KeyCode::Esc), [Action::ClearSearch]);
        assert!(!app.search.open);
        assert!(!app.search.searching);
        assert_eq!(app.search.submitted_query, None);
        app.on_session(SessionEvent::SearchResults {
            query: "dinner".to_owned(),
            results: vec![search_hit(1, "Avery Example", 10, "dinner")],
            unsupported: false,
            error: None,
        });
        assert_eq!(app.search.results, []);

        // Ctrl-K while searching also cancels RPC.
        assert_eq!(app.on_input(&ctrl_f), []);
        typed(&mut app, "dinner");
        advance_mono(SEARCH_DEBOUNCE);
        assert_eq!(
            app.on_tick(),
            [Action::SearchMessages {
                query: "dinner".to_owned(),
                chat_id: None,
            }]
        );
        assert!(app.search.searching);
        assert_eq!(app.on_input(&ctrl_k), [Action::ClearSearch]);
        assert!(!app.search.open);

        // Clicking outside overlay closes it and cancels in-flight search.
        assert_eq!(app.on_input(&ctrl_f), []);
        typed(&mut app, "coffee");
        advance_mono(SEARCH_DEBOUNCE);
        let _ = app.on_tick();
        draw(&mut app, 80, 24);
        assert_eq!(
            app.on_input(&click(Rect::new(0, 0, 1, 1))),
            [Action::ClearSearch]
        );
        assert!(!app.search.open);
    }

    #[test]
    fn unified_search_combines_chats_and_message_hits() {
        use crate::app::{SEARCH_DEBOUNCE, SearchTarget};
        use crate::test_support::search_hit;

        reset_mono();
        let ctrl_f = with(KeyCode::Char('f'), KeyModifiers::CONTROL);

        let mut app = connected();
        app.mono_clock = fake_mono_now;
        open(&mut app, 1, vec![message(10, "first coffee stop")]);

        // Debounced query matching BOTH a chat ("Book Club") and messages: typing resets debounce,
        // and Down steps cleanly from Chat(2) into Message(0) and Message(1).
        assert_eq!(app.on_input(&ctrl_f), []);
        typed(&mut app, "book");
        advance_mono(Duration::from_millis(200));
        assert_eq!(app.on_tick(), []);
        typed(&mut app, "s");
        advance_mono(Duration::from_millis(200));
        assert_eq!(app.on_tick(), []);
        press(&mut app, KeyCode::Backspace);
        advance_mono(SEARCH_DEBOUNCE);
        assert_eq!(
            app.on_tick(),
            [Action::SearchMessages {
                query: "book".to_owned(),
                chat_id: None,
            }]
        );
        app.on_session(SessionEvent::SearchResults {
            query: "book".to_owned(),
            results: vec![
                search_hit(2, "Book Club", 55, "book club tonight"),
                search_hit(3, "Casey Example", 60, "bring the book"),
            ],
            unsupported: false,
            error: None,
        });
        assert_eq!(
            app.search_targets(),
            [
                SearchTarget::Chat(2),
                SearchTarget::Message(0),
                SearchTarget::Message(1),
            ]
        );
        assert_eq!(app.search.cursor, 0);

        // Step down to Message(0) and open it -> opens chat 2, focuses Messages, sets pending jump.
        press(&mut app, KeyCode::Down);
        assert_eq!(app.search.cursor, 1);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChatAt {
                chat_id: 2,
                message_id: 55,
                at: now(),
            }]
        );
        assert!(!app.search.open);
        assert_eq!(app.focus, Focus::Messages);
        assert_eq!(app.active_message_search.as_deref(), Some("book"));
        assert_eq!(
            app.pending_search_jump,
            Some((2, 55, now(), "book".to_owned()))
        );
    }

    #[test]
    fn unified_search_mouse_and_post_jump_highlights() {
        use crate::app::{SEARCH_DEBOUNCE, SearchTarget};
        use crate::test_support::search_hit;

        reset_mono();
        let ctrl_f = with(KeyCode::Char('f'), KeyModifiers::CONTROL);

        let mut app = connected();
        app.mono_clock = fake_mono_now;
        open(
            &mut app,
            1,
            vec![
                message(10, "first coffee stop"),
                message(11, "nothing here"),
                message(12, "second COFFEE mug"),
                message(13, "third coffee bean"),
            ],
        );

        // Jumping to a message hit in the ALREADY-OPEN chat (1) preserves history without
        // re-emitting OpenChat, sets active_message_search, and supports mouse + n/N/Esc.
        assert_eq!(app.on_input(&ctrl_f), []);
        typed(&mut app, "coffee");
        advance_mono(SEARCH_DEBOUNCE);
        assert_eq!(
            app.on_tick(),
            [Action::SearchMessages {
                query: "coffee".to_owned(),
                chat_id: None,
            }]
        );
        app.on_session(SessionEvent::SearchResults {
            query: "coffee".to_owned(),
            results: vec![
                search_hit(1, "Avery Example", 10, "first coffee stop"),
                search_hit(1, "Avery Example", 12, "second COFFEE mug"),
            ],
            unsupported: false,
            error: None,
        });
        draw(&mut app, 80, 24);
        let overlay = app.areas.search_overlay.expect("search overlay bounds");
        assert_eq!(
            app.on_input(&click(Rect::new(overlay.x, overlay.y, 1, 1))),
            []
        );
        assert!(app.search.open);
        app.on_input(&mouse(MouseEventKind::ScrollDown, overlay));
        assert_eq!(app.search.cursor, 1);
        app.on_input(&mouse(MouseEventKind::ScrollUp, overlay));
        assert_eq!(app.search.cursor, 0);
        let msg1_rect = app
            .areas
            .search_rows
            .iter()
            .rev()
            .find(|(_, target)| *target == SearchTarget::Message(1))
            .expect("Message(1) rendered")
            .0;
        assert_eq!(app.on_input(&click(msg1_rect)), []);
        assert!(!app.search.open);
        assert_eq!(app.focus, Focus::Messages);
        assert_eq!(app.opened, Some(1));
        assert_eq!(app.message_cursor, Some(2));
        assert_eq!(app.active_message_search.as_deref(), Some("coffee"));
        assert_eq!(app.message_search_match, Some(1));
        assert_eq!(app.conversation.as_ref().unwrap().messages.len(), 4);

        // n / N step matches with wrap; Esc clears highlights.
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            (app.message_search_match, app.message_cursor),
            (Some(2), Some(3))
        );
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            (app.message_search_match, app.message_cursor),
            (Some(0), Some(0))
        );
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(
            (app.message_search_match, app.message_cursor),
            (Some(2), Some(3))
        );
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.active_message_search, None);
        assert_eq!(app.message_search_match, None);
    }

    #[test]
    fn unified_search_unsupported_falls_back_to_open_chat_and_jumps_in_place() {
        use crate::app::SEARCH_DEBOUNCE;

        reset_mono();
        let mut app = connected();
        app.mono_clock = fake_mono_now;
        open(
            &mut app,
            1,
            vec![
                message(10, "morning tea"),
                message(11, "lunch meeting"),
                message(12, "dinner plans"),
            ],
        );
        app.focus = Focus::Messages;
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "lunch");
        advance_mono(SEARCH_DEBOUNCE);
        assert_eq!(
            app.on_tick(),
            [Action::SearchMessages {
                query: "lunch".to_owned(),
                chat_id: None,
            }]
        );
        app.on_session(SessionEvent::SearchResults {
            query: "lunch".to_owned(),
            results: Vec::new(),
            unsupported: true,
            error: None,
        });
        assert!(app.search.local_fallback);
        assert_eq!(app.search.results.len(), 1);
        assert_eq!(app.search.results[0].message_id, 11);

        // Enter jumps directly to message 11 in the open chat with highlights active.
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert!(!app.search.open);
        assert_eq!(app.focus, Focus::Messages);
        assert_eq!(app.message_cursor, Some(1));
        assert_eq!(app.active_message_search.as_deref(), Some("lunch"));
        assert_eq!(app.message_search_match, Some(0));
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

    #[test]
    fn f_toggles_known_only_outside_compose_and_routes_navigation_through_visible_chats() {
        use crate::test_support::unknown_chat;

        let mut app = app();
        app.on_session(SessionEvent::Link(LinkState::Connected));
        let mut alex = chat(1, "Alex Example");
        alex.search_terms = "+15555550101 Alex Example".to_owned();
        let unknown = unknown_chat(2, "+15555550199");
        let jordan = chat(3, "Jordan Example");
        app.on_session(SessionEvent::Chats(vec![alex, unknown, jordan]));

        // Toggle on from List: hides unknown chat 2.
        assert_eq!(press(&mut app, KeyCode::Char('f')), []);
        assert!(app.known_only);
        assert_eq!(app.chat_cursor, 0);
        // Moving down opens chat 3 (Jordan), skipping hidden chat 2, and Enter focuses Compose.
        assert_eq!(
            press(&mut app, KeyCode::Down),
            [Action::OpenChat { chat_id: 3 }]
        );
        assert_eq!(app.chat_cursor, 1);
        assert_eq!(press(&mut app, KeyCode::Enter), []);

        // In Compose, 'f' types into draft rather than toggling filter.
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(typed(&mut app, "f"), []);
        assert_eq!(draft(&app, 3), "f");
        assert!(app.known_only);

        // In Messages, 'f' toggles known_only back off.
        app.focus = Focus::Messages;
        assert_eq!(press(&mut app, KeyCode::Char('f')), []);
        assert!(!app.known_only);

        // Mouse click & wheel on filtered list use visible_chats().
        app.focus = Focus::List;
        press(&mut app, KeyCode::Char('f'));
        assert!(app.known_only);
        draw(&mut app, 80, 20);
        assert_eq!(app.areas.chat_rows.len(), 2);
        let first_row = app.areas.chat_rows[0].0;
        let second_row = app.areas.chat_rows[1].0;
        assert_eq!(
            app.on_input(&click(first_row)),
            [Action::OpenChat { chat_id: 1 }]
        );
        assert_eq!(
            app.on_input(&click(second_row)),
            [Action::OpenChat { chat_id: 3 }]
        );
        app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.list));
        assert_eq!(app.chat_cursor, 0);
    }

    #[test]
    fn vim_and_chat_stepping_respect_visible_chats_and_clear_pending_key() {
        use crate::test_support::{search_hit, unknown_chat};

        let mut app = app();
        app.vim = true;
        app.on_session(SessionEvent::Link(LinkState::Connected));
        app.on_session(SessionEvent::Chats(vec![
            chat(1, "Alex Example"),
            unknown_chat(2, "+15555550199"),
            chat(3, "Jordan Example"),
        ]));
        let ctrl_n = with(KeyCode::Char('n'), KeyModifiers::CONTROL);
        let ctrl_p = with(KeyCode::Char('p'), KeyModifiers::CONTROL);
        let ctrl_f = with(KeyCode::Char('f'), KeyModifiers::CONTROL);
        let ctrl_k = with(KeyCode::Char('k'), KeyModifiers::CONTROL);

        // With known_only on, Ctrl-N / Ctrl-P step only across visible chats (1 <-> 3).
        assert_eq!(press(&mut app, KeyCode::Char('f')), []);
        assert!(app.known_only);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChat { chat_id: 1 }]
        );
        assert_eq!(app.on_input(&ctrl_n), [Action::OpenChat { chat_id: 3 }]);
        assert_eq!(app.chat_cursor, 1);
        assert_eq!(app.on_input(&ctrl_n), []);
        assert_eq!(app.on_input(&ctrl_p), [Action::OpenChat { chat_id: 1 }]);
        assert_eq!(app.chat_cursor, 0);

        // Vim `G` and `gg` in Focus::List clamp to visible_chats() (0..=1).
        app.focus = Focus::List;
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.chat_cursor, 1);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.pending_key, Some(PendingKey::G));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.chat_cursor, 0);
        assert_eq!(app.pending_key, None);

        // Unified Search can still jump to a chat hidden by known_only via open_chat_id.
        assert_eq!(app.on_input(&ctrl_k), []);
        typed(&mut app, "0199");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChat { chat_id: 2 }]
        );
        assert_eq!(app.opened, Some(2));
        assert!(!app.search.open);

        // Pending keys are cleared by Ctrl-F, Ctrl-K, f, /, n, N, and mouse wheel/click.
        app.on_session(SessionEvent::Conversation(Some(conversation(
            2,
            vec![
                message(10, "alpha first"),
                message(11, "middle"),
                message(12, "alpha last"),
            ],
        ))));
        app.focus = Focus::Messages;
        // n / N are no-ops when no message search is active.
        assert_eq!(press(&mut app, KeyCode::Char('n')), []);
        assert_eq!(press(&mut app, KeyCode::Char('N')), []);
        assert_eq!(app.message_cursor, None);

        // Pending `g` cleared by Ctrl-F and Ctrl-K.
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.pending_key, Some(PendingKey::G));
        app.on_input(&ctrl_f);
        assert_eq!(app.pending_key, None);
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.pending_key, Some(PendingKey::G));
        app.on_input(&ctrl_k);
        assert_eq!(app.pending_key, None);
        press(&mut app, KeyCode::Esc);

        // Pending `g` cancelled cleanly by f, /, n, N.
        for ch in ['f', '/', 'n', 'N'] {
            press(&mut app, KeyCode::Char('g'));
            assert_eq!(app.pending_key, Some(PendingKey::G));
            press(&mut app, KeyCode::Char(ch));
            assert_eq!(app.pending_key, None, "key {ch}");
        }

        // `/` in Messages opens Unified Search; jumping to a hit activates post-jump highlights
        // and `G`/`gg` sync message_search_match.
        press(&mut app, KeyCode::Char('/'));
        assert!(app.search.open);
        typed(&mut app, "alpha");
        let _ = press(&mut app, KeyCode::Enter);
        app.on_session(SessionEvent::SearchResults {
            query: "alpha".to_owned(),
            results: vec![search_hit(2, "+15555550199", 10, "alpha first")],
            unsupported: false,
            error: None,
        });
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert!(!app.search.open);
        assert_eq!(app.message_cursor, Some(0));
        assert_eq!(app.message_search_match, Some(0));
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.message_cursor, Some(2));
        assert_eq!(app.message_search_match, Some(1));
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.message_cursor, Some(0));
        assert_eq!(app.message_search_match, Some(0));

        // Mouse wheel/click clears pending key in Compose Normal mode too.
        app.focus = Focus::Compose;
        app.vim_mode = VimMode::Normal;
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(app.pending_key, Some(PendingKey::D));
        draw(&mut app, 80, 20);
        app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.messages));
        assert_eq!(app.pending_key, None);
    }

    #[test]
    fn after_draw_auto_opens_initially_selected_chat_once_and_enter_focuses_without_reloading() {
        let mut app = App::new(false, true);
        app.on_session(SessionEvent::Link(LinkState::Connected));
        // Before chats arrive, after_draw does nothing.
        assert_eq!(app.after_draw(), []);

        // Once the first chat list loads, after_draw opens the selected top chat without stealing
        // focus from the list.
        app.on_session(SessionEvent::Chats(vec![
            chat(1, "Alex Example"),
            chat(2, "Casey Example"),
        ]));
        assert_eq!(app.after_draw(), [Action::OpenChat { chat_id: 1 }]);
        assert_eq!(app.opened, Some(1));
        assert_eq!(app.focus, Focus::List);

        // Subsequent draws before Conversation arrives do not re-emit OpenChat.
        assert_eq!(app.after_draw(), []);

        // Pressing Enter on the already-opened top chat moves focus to Compose without re-fetching.
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(app.opened, Some(1));

        // If the auto-opened chat fails to load, after_draw does not loop retrying it, and an
        // explicit Enter retries opening it.
        let mut failing = connected();
        assert_eq!(failing.after_draw(), [Action::OpenChat { chat_id: 1 }]);
        failing.on_session(SessionEvent::OpenChatFailed { chat_id: 1 });
        assert_eq!(failing.opened, None);
        assert_eq!(failing.after_draw(), []);
        assert_eq!(
            press(&mut failing, KeyCode::Enter),
            [Action::OpenChat { chat_id: 1 }]
        );
    }

    #[test]
    fn search_hit_reopens_previous_chat_when_another_chat_open_is_in_flight() {
        use crate::test_support::search_hit;

        let mut app = connected();
        open(&mut app, 1, vec![message(10, "older dinner note")]);
        app.focus = Focus::List;
        // Moving down requests chat 2 while chat 1's conversation is still displayed.
        assert_eq!(
            press(&mut app, KeyCode::Down),
            [Action::OpenChat { chat_id: 2 }]
        );
        assert_eq!(app.opened, Some(2));
        assert_eq!(app.conversation.as_ref().map(|c| c.chat_id), Some(1));

        // Selecting a message hit in chat 1 must emit OpenChatAt { chat_id: 1, ... } so core
        // does not stay opening chat 2 and overwrite chat 1 when chat 2's history arrives.
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "dinner");
        app.search.submitted_query = Some("dinner".to_owned());
        app.on_session(SessionEvent::SearchResults {
            query: "dinner".to_owned(),
            results: vec![search_hit(1, "Alex Example", 10, "older dinner note")],
            unsupported: false,
            error: None,
        });
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChatAt {
                chat_id: 1,
                message_id: 10,
                at: now(),
            }]
        );
        assert_eq!(app.opened, Some(1));
        assert_eq!(app.focus, Focus::Messages);
    }

    #[test]
    fn search_hit_already_loaded_jumps_in_place_without_rpc_while_unloaded_emits_open_chat_at() {
        use crate::test_support::search_hit;

        let mut app = connected();
        open(&mut app, 1, lines(50..=100));
        app.focus = Focus::Messages;

        // Hit 75 is already loaded in open chat 1 -> jumps in place with 0 RPCs.
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "message");
        app.search.submitted_query = Some("message".to_owned());
        app.on_session(SessionEvent::SearchResults {
            query: "message".to_owned(),
            results: vec![
                search_hit(1, "Avery Example", 75, "message 75"),
                search_hit(1, "Avery Example", 12, "message 12"),
                search_hit(2, "Book Club", 8, "message 8"),
            ],
            unsupported: false,
            error: None,
        });
        // Query "message" matches no chat names, so search targets 0..3 are the three message hits.
        assert_eq!(app.search.cursor, 0);
        app.reveal_cursor = false;
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert_eq!(app.message_cursor, Some(25));
        assert!(app.reveal_cursor);

        // Hit 12 in same chat 1 is older than loaded window [50..=100] -> emits OpenChatAt and
        // clears stale cursor/scroll_anchor.
        app.scroll_anchor = Some((MessageKey::Row(75), 1));
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "message");
        app.search.submitted_query = Some("message".to_owned());
        app.on_session(SessionEvent::SearchResults {
            query: "message".to_owned(),
            results: vec![
                search_hit(1, "Avery Example", 75, "message 75"),
                search_hit(1, "Avery Example", 12, "message 12"),
                search_hit(2, "Book Club", 8, "message 8"),
            ],
            unsupported: false,
            error: None,
        });
        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChatAt {
                chat_id: 1,
                message_id: 12,
                at: now(),
            }]
        );
        assert_eq!(app.message_cursor, None);
        assert_eq!(app.scroll_anchor, None);

        // Hit 8 in closed chat 2 -> emits OpenChatAt.
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "message");
        app.search.submitted_query = Some("message".to_owned());
        app.on_session(SessionEvent::SearchResults {
            query: "message".to_owned(),
            results: vec![
                search_hit(1, "Avery Example", 75, "message 75"),
                search_hit(1, "Avery Example", 12, "message 12"),
                search_hit(2, "Book Club", 8, "message 8"),
            ],
            unsupported: false,
            error: None,
        });
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChatAt {
                chat_id: 2,
                message_id: 8,
                at: now(),
            }]
        );
        assert_eq!(app.opened, Some(2));
        assert_eq!(app.focus, Focus::Messages);
    }

    #[test]
    fn after_draw_suppresses_seen_and_triggers_load_newer_while_detached() {
        let mut app = connected();
        let mut view = conversation(1, lines(20..=50));
        view.has_newer = true;
        view.loading_newer = false;
        open_view(&mut app, view.clone());
        draw(&mut app, 80, 20);
        assert!(app.areas.newest_on_screen);

        // Detached newest_on_screen triggers LoadNewer and suppresses Seen.
        assert_eq!(app.after_draw(), [Action::LoadNewer]);
        // Repeated after_draw on same newest key does not re-emit.
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), []);

        // Scrolling away resets newer_asked; scrolling back retries LoadNewer.
        press(&mut app, KeyCode::PageUp);
        draw(&mut app, 80, 20);
        assert!(!app.areas.newest_on_screen);
        assert_eq!(app.after_draw(), []);
        assert_eq!(app.newer_asked, None);

        press(&mut app, KeyCode::PageDown);
        draw(&mut app, 80, 20);
        assert!(app.areas.newest_on_screen);
        assert_eq!(app.after_draw(), [Action::LoadNewer]);

        // loading_newer: true suppresses LoadNewer without wedging newer_asked.
        app.newer_asked = None;
        view.loading_newer = true;
        app.on_session(SessionEvent::Conversation(Some(view.clone())));
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), []);
        assert_eq!(app.newer_asked, None);

        // Once has_newer flips false, after_draw emits Seen.
        view.loading_newer = false;
        view.has_newer = false;
        app.on_session(SessionEvent::Conversation(Some(view)));
        draw(&mut app, 80, 20);
        assert_eq!(app.after_draw(), [Action::Seen { chat_id: 1 }]);
    }

    #[test]
    fn end_g_and_reopening_chat_from_list_emit_jump_to_latest_when_detached() {
        let mut app = connected();
        let mut view = conversation(1, lines(10..=30));
        view.has_newer = true;
        open_view(&mut app, view.clone());
        app.focus = Focus::Messages;
        app.scroll_from_bottom = 5;
        app.scroll_anchor = Some((MessageKey::Row(20), 1));
        app.message_cursor = Some(10);
        app.center_cursor = true;
        app.pending_search_jump = Some((1, 20, now(), "q".to_owned()));
        app.pending_recenter = Some((1, MessageKey::Row(20)));

        // Non-Vim End while detached emits JumpToLatest and resets state.
        assert_eq!(press(&mut app, KeyCode::End), [Action::JumpToLatest]);
        assert_eq!(app.scroll_from_bottom, 0);
        assert_eq!(app.scroll_anchor, None);
        assert_eq!(app.message_cursor, None);
        assert!(!app.center_cursor);
        assert_eq!(app.pending_search_jump, None);
        assert_eq!(app.pending_recenter, None);

        // Vim End and G while detached emit JumpToLatest.
        app.vim = true;
        app.scroll_from_bottom = 4;
        app.message_cursor = Some(5);
        assert_eq!(press(&mut app, KeyCode::End), [Action::JumpToLatest]);
        assert_eq!((app.scroll_from_bottom, app.message_cursor), (0, None));
        app.scroll_from_bottom = 4;
        app.message_cursor = Some(5);
        assert_eq!(press(&mut app, KeyCode::Char('G')), [Action::JumpToLatest]);
        assert_eq!((app.scroll_from_bottom, app.message_cursor), (0, None));

        // Re-opening already-open detached chat via Enter or click in chat list emits JumpToLatest.
        draw(&mut app, 80, 20);
        app.focus = Focus::List;
        app.chat_cursor = 0;
        assert_eq!(press(&mut app, KeyCode::Enter), [Action::JumpToLatest]);
        let (chat1_rect, chat1_id) = app.areas.chat_rows[0];
        assert_eq!(chat1_id, 1);
        assert_eq!(app.on_input(&click(chat1_rect)), [Action::JumpToLatest]);

        // When attached (has_newer=false), End and G jump to bottom loaded message with [].
        view.has_newer = false;
        app.on_session(SessionEvent::Conversation(Some(view)));
        app.focus = Focus::Messages;
        app.scroll_from_bottom = 5;
        app.vim = false;
        assert_eq!(press(&mut app, KeyCode::End), []);
        assert_eq!((app.message_cursor, app.scroll_from_bottom), (Some(20), 0));
        app.vim = true;
        app.message_cursor = Some(0);
        app.scroll_from_bottom = 5;
        assert_eq!(press(&mut app, KeyCode::Char('G')), []);
        assert_eq!((app.message_cursor, app.scroll_from_bottom), (Some(20), 0));
    }

    #[test]
    fn manual_scroll_or_cursor_clears_pending_recenter() {
        let mut app = connected();
        let mut view = conversation(1, lines(1..=30));
        view.has_newer = true;
        view.loading_newer = true;
        open_view(&mut app, view.clone());
        draw(&mut app, 80, 20);

        // Pressing k clears pending_recenter.
        app.pending_recenter = Some((1, MessageKey::Row(15)));
        app.focus = Focus::Messages;
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.pending_recenter, None);

        // Pressing PageUp clears pending_recenter.
        app.pending_recenter = Some((1, MessageKey::Row(15)));
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.pending_recenter, None);

        // Scrolling the wheel clears pending_recenter, so !loading_newer does not override scroll.
        app.pending_recenter = Some((1, MessageKey::Row(15)));
        app.message_cursor = Some(10);
        let scroll_before = app.scroll_from_bottom;
        app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.messages));
        assert_eq!(app.pending_recenter, None);
        assert!(app.scroll_from_bottom > scroll_before);

        view.loading_newer = false;
        app.on_session(SessionEvent::Conversation(Some(view)));
        assert_eq!(app.message_cursor, Some(10));
    }

    #[test]
    fn after_draw_skips_paging_while_disconnected_and_resets_asked_on_reconnect() {
        let mut app = connected();
        let mut view = conversation(1, lines(10..=12));
        view.has_older = true;
        view.has_newer = true;
        open_view(&mut app, view);

        app.on_session(SessionEvent::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: std::time::Duration::from_secs(1),
        }));
        draw(&mut app, 80, 20);
        assert!(app.areas.oldest_on_screen);
        assert!(app.areas.newest_on_screen);
        assert_eq!(app.after_draw(), []);
        assert_eq!(app.newer_asked, None);
        assert_eq!(app.older_asked, None);

        app.on_session(SessionEvent::Link(LinkState::Failed {
            reason: FailReason::ImsgNotFound,
        }));
        assert_eq!(app.after_draw(), []);
        assert_eq!(app.newer_asked, None);
        assert_eq!(app.older_asked, None);

        app.on_session(SessionEvent::Link(LinkState::Connected));
        assert_eq!(app.after_draw(), [Action::LoadNewer, Action::LoadOlder]);
        assert_eq!(app.newer_asked, Some(MessageKey::Row(12)));
        assert_eq!(app.older_asked, Some(MessageKey::Row(10)));

        // Reconnect clears previously recorded keys so stalled paging retries on the new link.
        app.on_session(SessionEvent::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: std::time::Duration::from_secs(1),
        }));
        assert_eq!(app.after_draw(), []);
        app.on_session(SessionEvent::Link(LinkState::Connected));
        assert_eq!(app.newer_asked, None);
        assert_eq!(app.older_asked, None);
        assert_eq!(app.after_draw(), [Action::LoadNewer, Action::LoadOlder]);
    }

    #[test]
    fn manual_navigation_and_detached_send_clear_center_cursor() {
        let mut app = connected();
        let mut view = conversation(1, lines(1..=30));
        view.has_newer = true;
        open_view(&mut app, view.clone());
        draw(&mut app, 80, 20);
        app.focus = Focus::Messages;

        app.center_cursor = true;
        press(&mut app, KeyCode::Char('k'));
        assert!(!app.center_cursor);

        app.center_cursor = true;
        press(&mut app, KeyCode::PageUp);
        assert!(!app.center_cursor);

        app.center_cursor = true;
        app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.messages));
        assert!(!app.center_cursor);

        app.active_message_search = Some("message".to_owned());
        app.center_cursor = true;
        press(&mut app, KeyCode::Char('n'));
        assert!(!app.center_cursor);

        app.vim = true;
        app.center_cursor = true;
        typed(&mut app, "gg");
        assert!(!app.center_cursor);
        app.vim = false;

        let (row_rect, _) = app.areas.message_rows[0];
        app.center_cursor = true;
        app.on_input(&click(row_rect));
        assert!(!app.center_cursor);

        // Sending while detached clears pending jump/recenter/center_cursor and newer_asked.
        app.pending_search_jump = Some((1, 15, now(), "message".to_owned()));
        app.pending_recenter = Some((1, MessageKey::Row(15)));
        app.center_cursor = true;
        app.newer_asked = Some(MessageKey::Row(30));
        app.focus = Focus::Compose;
        typed(&mut app, "back to live");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "back to live".to_owned()
            }]
        );
        assert_eq!(app.pending_search_jump, None);
        assert_eq!(app.pending_recenter, None);
        assert!(!app.center_cursor);
        assert_eq!(app.newer_asked, None);

        // Attached End also clears center_cursor via jump_messages_bottom.
        view.has_newer = false;
        app.on_session(SessionEvent::Conversation(Some(view)));
        app.focus = Focus::Messages;
        app.center_cursor = true;
        press(&mut app, KeyCode::End);
        assert!(!app.center_cursor);
    }

    #[test]
    fn shift_enter_in_vim_insert_inserts_newline_with_undo_and_normal_does_not_send() {
        let mut app = connected();
        app.vim = true;
        open(&mut app, 1, Vec::new());

        typed(&mut app, "first");
        assert_eq!(app.on_input(&with(KeyCode::Enter, KeyModifiers::SHIFT)), []);
        typed(&mut app, "second");
        assert_eq!(draft(&app, 1), "first\nsecond");

        // Esc enters Normal mode; Shift-Enter and Alt-Enter do NOT send in Normal mode.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.vim_mode, VimMode::Normal);
        assert_eq!(app.on_input(&with(KeyCode::Enter, KeyModifiers::SHIFT)), []);
        assert_eq!(app.on_input(&with(KeyCode::Enter, KeyModifiers::ALT)), []);
        assert_eq!(draft(&app, 1), "first\nsecond");

        // Undo reverts the insert session cleanly.
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "");

        // Plain Enter in Normal mode still sends.
        press(&mut app, KeyCode::Char('i'));
        typed(&mut app, "go");
        press(&mut app, KeyCode::Esc);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "go".to_owned()
            }]
        );
    }

    #[test]
    fn vim_esc_on_disabled_compose_leaves_compose_without_unclamped_normal() {
        // Disconnected compose: typing then disconnecting and pressing Esc leaves Compose cleanly.
        let mut app = connected();
        app.vim = true;
        let mut view = conversation(1, Vec::new());
        open_view(&mut app, view.clone());
        typed(&mut app, "hello");
        assert_eq!(app.drafts[&1].cursor(), 5);

        view.can_send = false;
        app.on_session(SessionEvent::Conversation(Some(view.clone())));
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(press(&mut app, KeyCode::Esc), []);
        assert_eq!(app.focus, Focus::Messages);

        // Reconnecting and returning to Compose starts in Insert mode (where EOL cursor is valid).
        view.can_send = true;
        app.on_session(SessionEvent::Conversation(Some(view)));
        press(&mut app, KeyCode::Tab);
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));
        press(&mut app, KeyCode::Esc);
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Normal));
        assert_eq!(app.drafts[&1].cursor(), 4);

        // Read-only compose: Esc leaves Compose directly without entering Normal mode.
        let mut ro = App::new(true, true);
        ro.vim = true;
        ro.on_session(SessionEvent::Link(LinkState::Connected));
        let mut ro_view = conversation(1, Vec::new());
        ro_view.can_send = false;
        ro.opened = Some(1);
        ro.on_session(SessionEvent::Conversation(Some(ro_view)));
        ro.focus = Focus::Compose;
        assert_eq!(press(&mut ro, KeyCode::Esc), []);
        assert_eq!(ro.focus, Focus::Messages);
    }

    #[test]
    fn e_copy_failed_send_preserves_vim_undo_stack() {
        let mut app = connected();
        app.vim = true;
        let mut failed = mine(5, "retry me");
        failed.send_state = Some(SendState::NotSent);
        open(&mut app, 1, vec![failed]);

        // Build two undo entries: "" -> "first" -> "first second".
        typed(&mut app, "first");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('A'));
        typed(&mut app, " second");
        assert_eq!(draft(&app, 1), "first second");

        // Leave compose, select the failed message, and press `e`.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Messages);
        app.message_cursor = Some(0);
        press(&mut app, KeyCode::Char('e'));
        assert_eq!((app.focus, app.vim_mode), (Focus::Compose, VimMode::Insert));
        assert_eq!(draft(&app, 1), "first second\nretry me");

        // Undoing steps back through `e`, then through prior draft edits.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "first second");
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "first");
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(draft(&app, 1), "");
    }

    #[test]
    fn click_ignores_stale_out_of_bounds_message_row() {
        let mut app = connected();
        open(
            &mut app,
            1,
            (1..=5)
                .map(|id| message(id, &format!("msg {id}")))
                .collect(),
        );
        draw(&mut app, 80, 20);
        let stale_rect = app
            .areas
            .message_rows
            .iter()
            .find(|(_, idx)| *idx == 4)
            .map(|(rect, _)| *rect)
            .expect("message 4 rendered");

        // Conversation shrinks before the next draw (same burst as click).
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![message(1, "only one")],
        ))));
        app.message_cursor = None;
        app.on_input(&click(stale_rect));
        assert_eq!(app.message_cursor, None);

        // Conversation closed before click is also ignored safely.
        app.on_session(SessionEvent::Conversation(None));
        app.on_input(&click(stale_rect));
        assert_eq!(app.message_cursor, None);
    }

    #[test]
    fn known_only_persists_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join(crate::state::UI_STATE_FILE);

        let mut app = connected();
        app.set_ui_state_path(state_path.clone());
        assert!(!app.known_only);
        app.focus = Focus::List;

        press(&mut app, KeyCode::Char('f'));
        assert!(app.known_only);
        assert!(state_path.exists());

        // Fresh App instance loads `known_only = true` from disk.
        let mut restarted = connected();
        restarted.set_ui_state_path(state_path.clone());
        assert!(restarted.known_only);

        // Toggling off persists `false`.
        restarted.focus = Focus::List;
        press(&mut restarted, KeyCode::Char('f'));
        assert!(!restarted.known_only);
        let mut third = connected();
        third.set_ui_state_path(state_path.clone());
        assert!(!third.known_only);

        // Malformed file defaults safely to `false`.
        std::fs::write(&state_path, "known_only = broken\n").unwrap();
        let mut fourth = connected();
        fourth.set_ui_state_path(state_path);
        assert!(!fourth.known_only);
    }

    #[test]
    fn ctrl_t_and_c_open_new_chat_modal_and_read_only_blocks_it() {
        // Ctrl-T opens from List, Messages, and Compose.
        for focus in [Focus::List, Focus::Messages, Focus::Compose] {
            let mut app = connected();
            open(&mut app, 1, Vec::new());
            app.focus = focus;
            assert_eq!(
                app.on_input(&with(KeyCode::Char('t'), KeyModifiers::CONTROL)),
                []
            );
            assert!(app.new_chat.open, "Ctrl-T should open from {focus:?}");
            // Esc closes without changing state.
            assert_eq!(press(&mut app, KeyCode::Esc), []);
            assert!(!app.new_chat.open);
        }

        // `c` opens from List and Messages, but types into Compose.
        for focus in [Focus::List, Focus::Messages] {
            let mut app = connected();
            open(&mut app, 1, Vec::new());
            app.focus = focus;
            assert_eq!(press(&mut app, KeyCode::Char('c')), []);
            assert!(app.new_chat.open, "c should open from {focus:?}");
        }
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(press(&mut app, KeyCode::Char('c')), []);
        assert!(!app.new_chat.open);
        assert_eq!(draft(&app, 1), "c");

        // Read-only mode blocks both Ctrl-T and c, setting transient status hint.
        let mut ro = connected();
        ro.read_only = true;
        ro.focus = Focus::List;
        assert_eq!(press(&mut ro, KeyCode::Char('c')), []);
        assert!(!ro.new_chat.open);
        assert_eq!(ro.status_hint.as_deref(), Some("read-only mode"));
        // Next normal key clears transient hint.
        let _ = press(&mut ro, KeyCode::Down);
        assert_eq!(ro.status_hint, None);
        assert_eq!(
            ro.on_input(&with(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            []
        );
        assert!(!ro.new_chat.open);
        assert_eq!(ro.status_hint.as_deref(), Some("read-only mode"));
    }

    #[test]
    fn new_chat_modal_paste_routes_into_modal_not_draft() {
        let mut app = connected();
        open(&mut app, 1, Vec::new());
        typed(&mut app, "existing draft");
        assert_eq!(
            app.on_input(&with(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            []
        );
        assert!(app.new_chat.open);

        assert_eq!(paste(&mut app, "+15555550199\n"), []);
        assert_eq!(app.new_chat.input.text(), "+15555550199 ");
        assert_eq!(draft(&app, 1), "existing draft");
    }

    #[test]
    fn new_chat_confirm_existing_opens_chat_and_new_handle_emits_start_direct_with_vim_insert() {
        let mut app = connected();
        app.vim = true;
        app.vim_mode = VimMode::Normal;
        app.focus = Focus::List;

        // Selecting an existing 1:1 chat opens it and focuses Compose in Vim Insert mode.
        press(&mut app, KeyCode::Char('c'));
        assert!(app.new_chat.open);
        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::OpenChat { chat_id: 2 }]
        );
        assert!(!app.new_chat.open);
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(app.vim_mode, VimMode::Insert);

        // Entering an invalid handle shows inline validation error without closing.
        app.vim_mode = VimMode::Normal;
        app.on_input(&with(KeyCode::Char('t'), KeyModifiers::CONTROL));
        typed(&mut app, "not-a-handle");
        assert_eq!(press(&mut app, KeyCode::Enter), []);
        assert!(app.new_chat.open);
        assert_eq!(
            app.new_chat.error.as_deref(),
            Some("Enter a phone number or email address")
        );

        // Replacing with a valid new phone emits StartDirect and focuses Compose in Vim Insert mode.
        app.new_chat.input.replace("(555) 555-0199");
        app.new_chat.error = None;
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::StartDirect {
                to: "(555) 555-0199".to_owned()
            }]
        );
        assert!(!app.new_chat.open);
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(app.vim_mode, VimMode::Insert);
    }

    #[test]
    fn direct_pane_send_uses_direct_draft_and_e_copies_failed_direct_send_back() {
        use tapback_core::session::DirectConversationView;

        let mut app = connected();
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: Vec::new(),
                can_send: true,
            },
        )));
        assert_eq!(app.focus, Focus::Compose);

        typed(&mut app, "Hello new person");
        assert_eq!(
            app.direct_drafts.get("+15555550199").map(Draft::text),
            Some("Hello new person")
        );
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "Hello new person".to_owned()
            }]
        );
        assert_eq!(
            app.direct_drafts.get("+15555550199").map(Draft::text),
            Some("")
        );

        // Failed send appears in direct pane; pressing `e` in Messages copies it back into direct_drafts.
        let mut failed = mine(0, "Hello new person");
        failed.key = MessageKey::Local(1);
        failed.send_state = Some(SendState::NotSent);
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: vec![failed],
                can_send: true,
            },
        )));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Messages);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.message_cursor, Some(0));
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(
            app.direct_drafts.get("+15555550199").map(Draft::text),
            Some("Hello new person")
        );
    }

    #[test]
    fn start_direct_resolving_to_existing_chat_keeps_compose_writable_and_syncs_cursor() {
        let mut app = connected();
        app.focus = Focus::List;
        app.chat_cursor = 0;

        // Open New Chat and confirm a Direct handle that core resolves directly to existing chat 3
        // (emitting Conversation(Some(3)) without DirectConversation).
        press(&mut app, KeyCode::Char('c'));
        typed(&mut app, "+15555550199");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::StartDirect {
                to: "+15555550199".to_owned()
            }]
        );
        assert_eq!(app.focus, Focus::Compose);

        app.on_session(SessionEvent::Conversation(Some(conversation(
            3,
            vec![message(10, "earlier")],
        ))));
        assert_eq!(app.opened, Some(3));
        assert_eq!(app.chat_cursor, 2);
        assert_eq!(app.focus, Focus::Compose);

        // Compose must remain writable and send into chat 3.
        typed(&mut app, "still works");
        assert_eq!(draft(&app, 3), "still works");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendText {
                text: "still works".to_owned()
            }]
        );
    }

    #[test]
    fn new_chat_modal_paste_with_tab_trims_and_confirms_direct_handle() {
        let mut app = connected();
        press(&mut app, KeyCode::Char('c'));
        assert!(app.new_chat.open);

        assert_eq!(paste(&mut app, "+1\t555\t5550199\t"), []);
        assert!(
            !app.new_chat.input.text().contains('\t'),
            "tab must be normalized to space: {:?}",
            app.new_chat.input.text()
        );
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::StartDirect {
                to: "+1 555 5550199".to_owned()
            }]
        );
        assert!(!app.new_chat.open);
    }

    #[test]
    fn ctrl_a_and_shift_a_open_attach_prompt_and_read_only_blocks_it() {
        let mut app = connected();
        app.opened = Some(1);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=1),
        ))));
        app.focus = Focus::Messages;

        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.attach_prompt.open);

        press(&mut app, KeyCode::Esc);
        assert!(!app.attach_prompt.open);

        press(&mut app, KeyCode::Char('A'));
        assert!(app.attach_prompt.open);
        press(&mut app, KeyCode::Esc);

        // Read-only mode blocks opening and surfaces a notice.
        let mut ro = App::new(true, false);
        ro.on_session(SessionEvent::Link(LinkState::Connected));
        ro.on_session(SessionEvent::Chats(vec![chat(1, "Avery")]));
        ro.opened = Some(1);
        let mut conv = conversation(1, lines(1..=1));
        conv.can_send = false;
        ro.on_session(SessionEvent::Conversation(Some(conv)));
        ro.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(!ro.attach_prompt.open);
        press(&mut ro, KeyCode::Char('A'));
        assert!(!ro.attach_prompt.open);
    }

    #[test]
    fn attach_prompt_tab_completes_paste_routes_and_enter_stages_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let photo_path = dir.path().join("photo one.png");
        std::fs::write(&photo_path, b"synthetic png").unwrap();
        let other = dir.path().join("photo two.png");
        std::fs::write(&other, b"synthetic png 2").unwrap();

        let mut app = connected();
        app.opened = Some(1);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=1),
        ))));

        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.attach_prompt.open);

        // Tab completes common prefix and populates candidates.
        paste(&mut app, &format!("{}/ph", dir.path().display()));
        press(&mut app, KeyCode::Tab);
        assert_eq!(
            app.attach_prompt.input.text(),
            format!("{}/photo ", dir.path().display())
        );
        assert_eq!(
            app.attach_prompt.candidates,
            ["photo one.png", "photo two.png"]
        );

        // Invalid path on Enter shows inline error without closing.
        press(&mut app, KeyCode::Enter);
        assert!(app.attach_prompt.open);
        assert!(app.attach_prompt.error.is_some());

        // Pasting a quoted drag-and-drop path and pressing Enter stages it and focuses Compose.
        app.attach_prompt.input = Draft::default();
        paste(&mut app, &format!("'{}'\n", photo_path.display()));
        press(&mut app, KeyCode::Enter);
        assert!(!app.attach_prompt.open);
        assert_eq!(app.focus, Focus::Compose);
        let staged = app
            .staged_attachments
            .get(&ComposeTarget::Chat(1))
            .expect("staged attachment");
        assert_eq!(staged.name, "photo one.png");
        assert_eq!(staged.kind, AttachmentKind::Photo);
        assert_eq!(staged.bytes, 13);
    }

    #[test]
    fn compose_paste_still_inserts_plain_text_never_attaches_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pic.png");
        std::fs::write(&file, b"synthetic").unwrap();

        let mut app = connected();
        app.opened = Some(1);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=1),
        ))));
        app.focus = Focus::Compose;

        let pasted = file.display().to_string();
        assert_eq!(paste(&mut app, &pasted), []);
        assert_eq!(draft(&app, 1), pasted);
        assert!(!app.staged_attachments.contains_key(&ComposeTarget::Chat(1)));
    }

    #[test]
    fn ctrl_v_queues_clipboard_read_and_on_clipboard_read_stages_chip_or_reports_error() {
        use crate::app::ActivityState;
        use crate::attach_prompt::StagedAttachment;
        use crate::clipboard::ClipboardError;

        let mut app = connected();
        app.opened = Some(1);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=1),
        ))));
        app.focus = Focus::Compose;

        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::CONTROL));
        assert_eq!(app.take_clipboard_request(), Some(ComposeTarget::Chat(1)));
        assert_eq!(app.take_clipboard_request(), None);

        let staged = StagedAttachment {
            path: PathBuf::from("/synthetic/cache/clipboard/clip-1.png"),
            name: "clip-1.png".to_owned(),
            bytes: 42,
            kind: AttachmentKind::Photo,
        };
        app.on_clipboard_read(ComposeTarget::Chat(1), Ok(staged.clone()));
        assert_eq!(
            app.staged_attachments.get(&ComposeTarget::Chat(1)),
            Some(&staged)
        );
        assert_eq!(app.focus, Focus::Compose);

        app.on_clipboard_read(ComposeTarget::Chat(1), Err(ClipboardError::Empty));
        assert!(matches!(
            app.activity.as_ref().map(|a| &a.state),
            Some(ActivityState::Notice(msg)) if msg.contains("no image")
        ));

        app.on_clipboard_read(
            ComposeTarget::Chat(1),
            Err(ClipboardError::MissingTool("wl-paste")),
        );
        assert!(matches!(
            app.activity.as_ref().map(|a| &a.state),
            Some(ActivityState::Notice(msg)) if msg.contains("wl-paste")
        ));
    }

    #[test]
    fn alt_v_triggers_clipboard_read_in_compose_and_attach_modal() {
        let mut app = connected();
        app.opened = Some(1);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=1),
        ))));
        app.focus = Focus::Compose;

        // Alt-V in standard compose queues clipboard read without inserting 'v'.
        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::ALT));
        assert_eq!(app.take_clipboard_request(), Some(ComposeTarget::Chat(1)));
        assert_eq!(draft(&app, 1), "");

        // Unrelated modifiers do not trigger clipboard paste.
        for mods in [
            KeyModifiers::ALT | KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::SUPER,
        ] {
            app.on_input(&with(KeyCode::Char('v'), mods));
            assert_eq!(app.take_clipboard_request(), None, "mods={mods:?}");
        }

        // Works in both Vim Insert and Vim Normal modes in Compose.
        app.vim = true;
        app.vim_mode = VimMode::Insert;
        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::ALT));
        assert_eq!(app.take_clipboard_request(), Some(ComposeTarget::Chat(1)));

        app.vim_mode = VimMode::Normal;
        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::ALT));
        assert_eq!(app.take_clipboard_request(), Some(ComposeTarget::Chat(1)));

        // Works inside the Attach file modal and closes it, while ignoring extra modifiers.
        app.focus = Focus::Messages;
        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.attach_prompt.open);
        app.on_input(&with(
            KeyCode::Char('v'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert!(app.attach_prompt.open);
        assert_eq!(app.take_clipboard_request(), None);

        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::ALT));
        assert!(!app.attach_prompt.open);
        assert_eq!(app.take_clipboard_request(), Some(ComposeTarget::Chat(1)));
    }

    #[test]
    fn enter_in_compose_sends_attachment_alone_or_with_caption_and_ctrl_x_clears_chip() {
        use crate::attach_prompt::StagedAttachment;

        let mut app = connected();
        app.opened = Some(1);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=1),
        ))));
        app.focus = Focus::Compose;

        let staged = StagedAttachment {
            path: PathBuf::from("/synthetic/pic.png"),
            name: "pic.png".to_owned(),
            bytes: 100,
            kind: AttachmentKind::Photo,
        };
        app.staged_attachments
            .insert(ComposeTarget::Chat(1), staged.clone());
        typed(&mut app, "keep this draft");

        // Ctrl-X removes the chip without clearing draft text.
        app.on_input(&with(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(!app.staged_attachments.contains_key(&ComposeTarget::Chat(1)));
        assert_eq!(draft(&app, 1), "keep this draft");

        // Enter with attachment + caption sends both and clears both.
        app.staged_attachments
            .insert(ComposeTarget::Chat(1), staged.clone());
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendAttachment {
                path: staged.path.clone(),
                text: Some("keep this draft".to_owned()),
            }]
        );
        assert!(!app.staged_attachments.contains_key(&ComposeTarget::Chat(1)));
        assert_eq!(draft(&app, 1), "");

        // Enter with attachment alone (empty draft) sends with text: None.
        app.staged_attachments
            .insert(ComposeTarget::Chat(1), staged.clone());
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendAttachment {
                path: staged.path,
                text: None,
            }]
        );
        assert!(!app.staged_attachments.contains_key(&ComposeTarget::Chat(1)));
    }

    #[test]
    fn e_on_failed_attachment_send_restores_caption_and_restages_local_file() {
        use crate::attach_prompt::inspect_attachment;
        use crate::clipboard::{ClipboardImage, save_clipboard_image};

        let cache = tempfile::tempdir().unwrap();
        let img = ClipboardImage {
            bytes: b"\x89PNG\r\n\x1a\nsynthetic".to_vec(),
            ext: "png",
        };
        let saved = save_clipboard_image(cache.path(), &img).unwrap();
        let staged = inspect_attachment(&saved).unwrap();

        let mut app = connected();
        app.opened = Some(1);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            lines(1..=1),
        ))));
        app.focus = Focus::Compose;
        app.staged_attachments
            .insert(ComposeTarget::Chat(1), staged.clone());
        typed(&mut app, "screenshot caption");

        let actions = press(&mut app, KeyCode::Enter);
        assert_eq!(
            actions,
            [Action::SendAttachment {
                path: staged.path.clone(),
                text: Some("screenshot caption".to_owned()),
            }]
        );

        // Session echoes back the local outgoing row as NotSent.
        let mut failed = mine(0, "screenshot caption");
        failed.key = MessageKey::Local(7);
        failed.send_state = Some(SendState::NotSent);
        failed.attachments = vec![AttachmentView {
            kind: AttachmentKind::Photo,
            name: staged.name.clone(),
            bytes: Some(staged.bytes),
            preview: PreviewState::None,
        }];
        let mut msgs = lines(1..=1);
        msgs.push(failed);
        app.on_session(SessionEvent::Conversation(Some(conversation(1, msgs))));

        // User selects the failed row in Messages and presses `e`.
        app.focus = Focus::Messages;
        app.message_cursor = Some(1);
        press(&mut app, KeyCode::Char('e'));

        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(draft(&app, 1), "screenshot caption");
        let restaged = app
            .staged_attachments
            .get(&ComposeTarget::Chat(1))
            .expect("re-staged clipboard file");
        assert_eq!(restaged.path, staged.path);
        assert_eq!(restaged.name, staged.name);
    }

    #[test]
    fn direct_attach_prompt_ctrl_a_and_a_stage_ctrl_x_and_send_attachment() {
        use tapback_core::session::DirectConversationView;

        let dir = tempfile::tempdir().unwrap();
        let photo_path = dir.path().join("shot.png");
        std::fs::write(&photo_path, b"synthetic png").unwrap();
        let canonical_photo = std::fs::canonicalize(&photo_path).unwrap();

        let mut app = connected();
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: Vec::new(),
                can_send: true,
            },
        )));

        // `A` outside compose opens Attach file modal in virtual direct mode.
        app.focus = Focus::Messages;
        press(&mut app, KeyCode::Char('A'));
        assert!(app.attach_prompt.open);
        press(&mut app, KeyCode::Esc);
        assert!(!app.attach_prompt.open);

        // `Ctrl-A` in compose opens Attach file modal, Enter stages file and focuses Compose.
        app.focus = Focus::Compose;
        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.attach_prompt.open);
        paste(&mut app, &photo_path.display().to_string());
        press(&mut app, KeyCode::Enter);
        assert!(!app.attach_prompt.open);
        assert_eq!(app.focus, Focus::Compose);
        let staged = app
            .active_staged_attachment()
            .expect("staged attachment on direct chat");
        assert_eq!(staged.name, "shot.png");
        assert_eq!(staged.kind, AttachmentKind::Photo);

        // `Ctrl-X` removes the staged attachment without clearing direct draft text.
        typed(&mut app, "first hello");
        app.on_input(&with(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(app.active_staged_attachment().is_none());
        assert_eq!(
            app.direct_drafts.get("+15555550199").map(Draft::text),
            Some("first hello")
        );

        // Re-attach and press Enter -> sends attachment + caption and clears both.
        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        paste(&mut app, &photo_path.display().to_string());
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendAttachment {
                path: canonical_photo.clone(),
                text: Some("first hello".to_owned()),
            }]
        );
        assert!(app.active_staged_attachment().is_none());
        assert_eq!(
            app.direct_drafts.get("+15555550199").map(Draft::text),
            Some("")
        );

        // Re-attach with empty draft -> sends attachment alone (`text: None`).
        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        paste(&mut app, &photo_path.display().to_string());
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendAttachment {
                path: canonical_photo,
                text: None,
            }]
        );
        assert!(app.active_staged_attachment().is_none());
    }

    #[test]
    fn direct_e_on_failed_attachment_restores_caption_and_restages_file() {
        use tapback_core::session::DirectConversationView;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clip.png");
        std::fs::write(&file, b"\x89PNG\r\n\x1a\nsynthetic").unwrap();
        let canonical = std::fs::canonicalize(&file).unwrap();

        let mut app = connected();
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: Vec::new(),
                can_send: true,
            },
        )));

        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        paste(&mut app, &file.display().to_string());
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "retry me");
        let actions = press(&mut app, KeyCode::Enter);
        assert_eq!(
            actions,
            [Action::SendAttachment {
                path: canonical.clone(),
                text: Some("retry me".to_owned()),
            }]
        );

        let mut failed = mine(0, "retry me");
        failed.key = MessageKey::Local(5);
        failed.send_state = Some(SendState::NotSent);
        failed.attachments = vec![AttachmentView {
            kind: AttachmentKind::Photo,
            name: "clip.png".to_owned(),
            bytes: Some(17),
            preview: PreviewState::None,
        }];
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: vec![failed],
                can_send: true,
            },
        )));

        app.focus = Focus::Messages;
        app.message_cursor = Some(0);
        press(&mut app, KeyCode::Char('e'));

        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(
            app.direct_drafts.get("+15555550199").map(Draft::text),
            Some("retry me")
        );
        let restaged = app
            .active_staged_attachment()
            .expect("re-staged direct attachment");
        assert_eq!(restaged.path, canonical);
        assert_eq!(restaged.name, "clip.png");
    }

    #[test]
    fn direct_staged_attachment_carries_over_on_transition_to_real_chat() {
        use tapback_core::session::DirectConversationView;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("followup.pdf");
        std::fs::write(&file, b"synthetic pdf").unwrap();
        let canonical = std::fs::canonicalize(&file).unwrap();

        let mut app = connected();
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: Vec::new(),
                can_send: true,
            },
        )));

        app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        paste(&mut app, &file.display().to_string());
        press(&mut app, KeyCode::Enter);
        assert!(app.active_staged_attachment().is_some());

        // Session exits direct mode and opens the newly created real chat 99.
        app.on_session(SessionEvent::DirectConversation(None));
        app.on_session(SessionEvent::Conversation(Some(conversation(
            99,
            lines(1..=1),
        ))));

        let carried = app
            .active_staged_attachment()
            .expect("staged attachment carried into real chat");
        assert_eq!(carried.path, canonical);
        assert_eq!(carried.name, "followup.pdf");
    }

    #[test]
    fn direct_ctrl_v_in_compose_and_attach_modal_queues_and_stages_clipboard_image() {
        use tapback_core::session::DirectConversationView;

        use crate::attach_prompt::StagedAttachment;

        let mut app = connected();
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550199".to_owned(),
                messages: Vec::new(),
                can_send: true,
            },
        )));

        // Ctrl-V in compose queues clipboard read for ComposeTarget::Direct.
        app.focus = Focus::Compose;
        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::CONTROL));
        assert_eq!(
            app.take_clipboard_request(),
            Some(ComposeTarget::Direct("+15555550199".to_owned()))
        );

        // Ctrl-V inside Attach file modal closes modal and queues clipboard read for Direct.
        app.focus = Focus::Messages;
        press(&mut app, KeyCode::Char('A'));
        assert!(app.attach_prompt.open);
        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::CONTROL));
        assert!(!app.attach_prompt.open);
        assert_eq!(
            app.take_clipboard_request(),
            Some(ComposeTarget::Direct("+15555550199".to_owned()))
        );

        // Background clipboard result stages the chip and focuses Compose (Insert).
        let staged = StagedAttachment {
            path: PathBuf::from("/synthetic/cache/clipboard/direct-clip.png"),
            name: "direct-clip.png".to_owned(),
            bytes: 64,
            kind: AttachmentKind::Photo,
        };
        app.on_clipboard_read(
            ComposeTarget::Direct("+15555550199".to_owned()),
            Ok(staged.clone()),
        );
        assert_eq!(app.active_staged_attachment(), Some(&staged));
        assert_eq!(app.focus, Focus::Compose);
        assert_eq!(app.vim_mode, VimMode::Insert);

        // Pending clipboard target and pending sent attachment rewrite on transition to real chat.
        app.on_input(&with(KeyCode::Char('v'), KeyModifiers::CONTROL));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("later.png");
        std::fs::write(&file, b"synthetic png").unwrap();
        let canonical = std::fs::canonicalize(&file).unwrap();
        app.staged_attachments.insert(
            ComposeTarget::Direct("+15555550199".to_owned()),
            StagedAttachment {
                path: file.clone(),
                name: "later.png".to_owned(),
                bytes: 13,
                kind: AttachmentKind::Photo,
            },
        );
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [Action::SendAttachment {
                path: file.clone(),
                text: None,
            }]
        );
        app.on_session(SessionEvent::DirectConversation(None));
        let mut failed = mine(0, "");
        failed.key = MessageKey::Local(9);
        failed.send_state = Some(SendState::NotSent);
        failed.attachments = vec![AttachmentView {
            kind: AttachmentKind::Photo,
            name: "later.png".to_owned(),
            bytes: Some(13),
            preview: PreviewState::None,
        }];
        app.on_session(SessionEvent::Conversation(Some(conversation(
            99,
            vec![failed],
        ))));
        assert_eq!(app.take_clipboard_request(), Some(ComposeTarget::Chat(99)));
        app.focus = Focus::Messages;
        app.message_cursor = Some(0);
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(
            app.active_staged_attachment().map(|s| s.path.as_path()),
            Some(canonical.as_path())
        );
    }

    fn thread_fixture() -> Vec<MessageView> {
        use crate::test_support::at;
        use tapback_core::session::ReplyView;

        let mut parent = message(10, "parent message");
        parent.at = at("2026-12-09T14:00:00Z");
        parent.thread_id = Some("M1".to_owned());
        parent.thread_reply_count = 2;

        let mut standalone = mine(11, "standalone message");
        standalone.at = at("2026-12-09T14:00:05Z");

        let mut r1 = mine(12, "first reply");
        r1.at = at("2026-12-09T14:00:10Z");
        r1.reply = Some(ReplyView::Quote("parent message".to_owned()));
        r1.thread_id = Some("M1".to_owned());
        r1.thread_reply_count = 2;

        let mut r2 = message(13, "second reply");
        r2.at = at("2026-12-09T14:00:20Z");
        r2.reply = Some(ReplyView::Quote("parent message".to_owned()));
        r2.thread_id = Some("M1".to_owned());
        r2.thread_reply_count = 2;

        vec![parent, standalone, r1, r2]
    }

    #[test]
    fn pressing_t_opens_and_closes_thread_overlay_in_standard_and_vim_modes() {
        for vim in [false, true] {
            let mut app = connected();
            app.vim = vim;
            app.on_session(SessionEvent::Conversation(Some(conversation(
                1,
                thread_fixture(),
            ))));
            app.focus = Focus::Messages;

            // Standalone message: `t` is a no-op.
            app.message_cursor = Some(1);
            assert_eq!(press(&mut app, KeyCode::Char('t')), []);
            assert_eq!(app.thread.open_thread_id, None);

            // Parent message: `t` opens thread with cursor on parent (index 0).
            app.message_cursor = Some(0);
            assert_eq!(press(&mut app, KeyCode::Char('t')), []);
            assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
            assert_eq!(app.thread.cursor, 0);

            // Paste and Ctrl-A are ignored while thread overlay is open (read-only).
            assert_eq!(paste(&mut app, "ignored paste"), []);
            assert_eq!(draft(&app, 1), "");
            assert_eq!(
                app.on_input(&with(KeyCode::Char('a'), KeyModifiers::CONTROL)),
                []
            );
            assert!(!app.attach_prompt.open);
            assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));

            // Esc closes thread and preserves main focus and cursor.
            assert_eq!(press(&mut app, KeyCode::Esc), []);
            assert_eq!(app.thread.open_thread_id, None);
            assert_eq!(app.focus, Focus::Messages);
            assert_eq!(app.message_cursor, Some(0));

            // Reply message: `t` opens thread with cursor on that reply (index 2: [parent, r1, r2]).
            app.message_cursor = Some(3);
            assert_eq!(press(&mut app, KeyCode::Char('t')), []);
            assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
            assert_eq!(app.thread.cursor, 2);

            // `t` toggles the thread overlay closed and preserves main focus.
            assert_eq!(press(&mut app, KeyCode::Char('t')), []);
            assert_eq!(app.thread.open_thread_id, None);
            assert_eq!(app.focus, Focus::Messages);
            assert_eq!(app.message_cursor, Some(3));

            // Ctrl-F / Ctrl-K / Ctrl-T close thread and open Search / New Chat.
            press(&mut app, KeyCode::Char('t'));
            assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
            app.on_input(&with(KeyCode::Char('f'), KeyModifiers::CONTROL));
            assert_eq!(app.thread.open_thread_id, None);
            assert!(app.search.open);
            press(&mut app, KeyCode::Esc);

            press(&mut app, KeyCode::Char('t'));
            app.on_input(&with(KeyCode::Char('k'), KeyModifiers::CONTROL));
            assert_eq!(app.thread.open_thread_id, None);
            assert!(app.search.open);
            press(&mut app, KeyCode::Esc);

            press(&mut app, KeyCode::Char('t'));
            app.on_input(&with(KeyCode::Char('t'), KeyModifiers::CONTROL));
            assert_eq!(app.thread.open_thread_id, None);
            assert!(app.new_chat.open);
        }
    }

    #[test]
    fn clicking_thread_footer_or_quote_line_opens_thread_overlay_and_clicking_outside_closes() {
        let mut app = connected();
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            thread_fixture(),
        ))));
        draw(&mut app, 100, 30);

        // Find the quote trigger on r1 (message index 2) and parent footer trigger (message index 0).
        let quote_trigger = app
            .areas
            .thread_triggers
            .iter()
            .find(|(_, tid, idx)| tid == "M1" && *idx == 2)
            .cloned()
            .expect("quote trigger on r1");
        let parent_footer = app
            .areas
            .thread_triggers
            .iter()
            .find(|(_, tid, idx)| tid == "M1" && *idx == 0)
            .cloned()
            .expect("footer trigger on parent");

        // Clicking quote line selects message and opens thread with cursor on r1 (projected index 1).
        assert_eq!(app.on_input(&click(quote_trigger.0)), []);
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
        assert_eq!(app.focus, Focus::Messages);
        assert_eq!(app.message_cursor, Some(2));
        assert_eq!(app.thread.cursor, 1);

        // Draw with thread open and click the parent row inside the modal.
        draw(&mut app, 100, 30);
        assert!(app.areas.thread_overlay.width > 0);
        assert_eq!(app.areas.thread_rows.len(), 3);
        let parent_row = app.areas.thread_rows[0].0;
        assert_eq!(app.on_input(&click(parent_row)), []);
        assert_eq!(app.thread.cursor, 0);
        // Click inside modal must NOT leak to main timeline cursor behind the modal.
        assert_eq!(app.message_cursor, Some(2));

        // Clicking outside the modal (on a chat row at top-left) closes thread without switching chats.
        let outside = Rect::new(0, 0, 1, 1);
        assert!(
            !app.areas
                .thread_overlay
                .contains((outside.x, outside.y).into())
        );
        assert_eq!(app.on_input(&click(outside)), []);
        assert_eq!(app.thread.open_thread_id, None);
        assert_eq!(app.focus, Focus::Messages);

        // Clicking the `↳ 2 replies` footer on the parent selects parent and opens thread at cursor 0.
        draw(&mut app, 100, 30);
        assert_eq!(app.on_input(&click(parent_footer.0)), []);
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
        assert_eq!(app.message_cursor, Some(0));
        assert_eq!(app.thread.cursor, 0);
    }

    fn long_thread_with_attachments() -> Vec<MessageView> {
        use crate::test_support::at;
        use tapback_core::session::ReplyView;

        let mut msgs = Vec::new();
        let mut parent = message(100, "parent topic");
        parent.at = at("2026-12-09T14:00:00Z");
        parent.thread_id = Some("M1".to_owned());
        parent.thread_reply_count = 10;
        msgs.push(parent);

        for i in 0..10_i64 {
            let mut reply = if i % 2 == 0 {
                mine(101 + i, &format!("reply number {i}"))
            } else {
                message(101 + i, &format!("reply number {i}"))
            };
            reply.at = at(&format!("2026-12-09T14:{:02}:00Z", 1 + i));
            reply.reply = Some(ReplyView::Quote("parent topic".to_owned()));
            reply.thread_id = Some("M1".to_owned());
            reply.thread_reply_count = 10;
            if i == 0 {
                reply.attachments = vec![photo("snap.jpg")];
            } else if i == 1 {
                reply.attachments = vec![
                    AttachmentView {
                        kind: AttachmentKind::File,
                        name: "notes.pdf".to_owned(),
                        bytes: Some(2048),
                        preview: PreviewState::None,
                    },
                    AttachmentView {
                        kind: AttachmentKind::File,
                        name: "slides.pdf".to_owned(),
                        bytes: Some(4096),
                        preview: PreviewState::None,
                    },
                ];
            }
            msgs.push(reply);
        }
        msgs
    }

    #[test]
    fn thread_overlay_navigation_and_attachments_work() {
        let (mut app, _backend) = app_with_images();
        app.on_session(SessionEvent::Link(LinkState::Connected));
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            long_thread_with_attachments(),
        ))));
        app.focus = Focus::Messages;
        app.message_cursor = Some(2); // reply 1 (projected index 2)
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
        assert_eq!(app.thread.cursor, 2);

        draw(&mut app, 80, 16);

        // Standard navigation: j/k/Up/Down/Home/End/PageUp/PageDown.
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.thread.cursor, 1);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.thread.cursor, 2);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.thread.cursor, 1);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.thread.cursor, 2);

        press(&mut app, KeyCode::End);
        assert_eq!((app.thread.cursor, app.thread.scroll_from_bottom), (10, 0));

        press(&mut app, KeyCode::PageUp);
        let scrolled = app.thread.scroll_from_bottom;
        assert!(scrolled > 0);
        press(&mut app, KeyCode::PageDown);
        assert!(app.thread.scroll_from_bottom < scrolled);

        press(&mut app, KeyCode::Home);
        assert_eq!(app.thread.cursor, 0);
        draw(&mut app, 80, 16);
        assert!(app.thread.scroll_from_bottom > 0);

        // Vim navigation: G, gg, Ctrl-U, Ctrl-D.
        app.vim = true;
        press(&mut app, KeyCode::Char('G'));
        assert_eq!((app.thread.cursor, app.thread.scroll_from_bottom), (10, 0));
        draw(&mut app, 80, 16);

        app.on_input(&with(KeyCode::Char('u'), KeyModifiers::CONTROL));
        let after_u = app.thread.scroll_from_bottom;
        assert!(after_u > 0);
        app.on_input(&with(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.thread.scroll_from_bottom < after_u);

        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.thread.cursor, 0);

        // Attachments: reply 0 (index 1) has unloaded photo -> LoadPreview.
        press(&mut app, KeyCode::Char('j'));
        let load_preview = [Action::LoadPreview {
            message_id: 101,
            index: 0,
        }];
        assert_eq!(press(&mut app, KeyCode::Enter), load_preview);
        assert_eq!(press(&mut app, KeyCode::Char('1')), load_preview);

        // Reply 1 (index 2) has two file attachments -> OpenAttachment for Enter, 1, 2.
        press(&mut app, KeyCode::Char('j'));
        let open_first = [Action::OpenAttachment {
            message_id: 102,
            index: 0,
        }];
        assert_eq!(press(&mut app, KeyCode::Enter), open_first);
        assert_eq!(press(&mut app, KeyCode::Char('1')), open_first);
        assert_eq!(
            press(&mut app, KeyCode::Char('2')),
            [Action::OpenAttachment {
                message_id: 102,
                index: 1
            }]
        );
        assert_eq!(press(&mut app, KeyCode::Char('3')), []);

        // Clicking a placeholder inside the thread modal activates its attachment.
        draw(&mut app, 80, 16);
        let placeholder = app
            .areas
            .thread_placeholders
            .iter()
            .find(|(_, msg_id, idx)| *msg_id == 102 && *idx == 0)
            .copied()
            .expect("placeholder for reply 1 attachment 0");
        assert_eq!(app.on_input(&click(placeholder.0)), open_first);

        // Wheel scrolls thread when inside overlay and never leaks to main timeline.
        press(&mut app, KeyCode::End);
        draw(&mut app, 80, 16);
        app.on_input(&mouse(MouseEventKind::ScrollUp, Rect::new(0, 0, 1, 1)));
        assert_eq!(
            (app.thread.scroll_from_bottom, app.scroll_from_bottom),
            (0, 0)
        );
        app.on_input(&mouse(MouseEventKind::ScrollUp, app.areas.thread_overlay));
        assert!(app.thread.scroll_from_bottom > 0);
        assert_eq!(app.scroll_from_bottom, 0);
    }

    #[test]
    fn thread_overlay_updates_live_and_closes_on_chat_switch_or_all_replies_unsent() {
        use crate::test_support::at;
        use tapback_core::session::{Body, DirectConversationView, ReplyView};

        let mut app = connected();
        let mut parent = message(10, "parent message");
        parent.at = at("2026-12-09T14:00:00Z");
        parent.thread_id = Some("M1".to_owned());
        parent.thread_reply_count = 1;

        let mut r1 = mine(11, "first reply");
        r1.at = at("2026-12-09T14:00:10Z");
        r1.reply = Some(ReplyView::Quote("parent message".to_owned()));
        r1.thread_id = Some("M1".to_owned());
        r1.thread_reply_count = 1;

        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![parent.clone(), r1.clone()],
        ))));
        app.focus = Focus::Messages;
        app.message_cursor = Some(1);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
        assert_eq!(app.thread.cursor, 1);
        assert_eq!(app.thread.scroll_from_bottom, 0);
        draw(&mut app, 100, 24);

        // Live conversation update appends a new reply to the open thread.
        let mut parent_2 = parent.clone();
        parent_2.thread_reply_count = 2;
        let mut r1_2 = r1.clone();
        r1_2.thread_reply_count = 2;
        let mut r2 = message(12, "live reply arrived");
        r2.at = at("2026-12-09T14:00:20Z");
        r2.reply = Some(ReplyView::Quote("parent message".to_owned()));
        r2.thread_id = Some("M1".to_owned());
        r2.thread_reply_count = 2;

        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![parent_2, r1_2, r2],
        ))));
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
        assert_eq!(app.thread.cursor, 1);
        assert_eq!(app.thread.scroll_from_bottom, 0);
        let (p, replies) = app.thread_messages();
        assert_eq!(p.map(|m| m.key), Some(MessageKey::Row(10)));
        assert_eq!(replies.len(), 2);
        let term = draw(&mut app, 100, 24);
        assert!(screen(&term).join("\n").contains("live reply arrived"));

        // Unsending all replies closes the thread overlay.
        let mut parent_0 = parent.clone();
        parent_0.thread_id = None;
        parent_0.thread_reply_count = 0;
        let mut r1_unsent = message(11, "");
        r1_unsent.body = Body::Unsent;
        let mut r2_unsent = message(12, "");
        r2_unsent.body = Body::Unsent;
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![parent_0, r1_unsent, r2_unsent],
        ))));
        assert_eq!(app.thread.open_thread_id, None);

        // Switching to another chat closes an open thread.
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![parent.clone(), r1.clone()],
        ))));
        app.open_thread("M1".to_owned(), Some(MessageKey::Row(11)));
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
        app.on_session(SessionEvent::Conversation(Some(conversation(
            2,
            vec![message(20, "other chat")],
        ))));
        assert_eq!(app.thread.open_thread_id, None);

        // Switching to a direct conversation closes an open thread.
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![parent, r1],
        ))));
        app.open_thread("M1".to_owned(), Some(MessageKey::Row(11)));
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));
        app.on_session(SessionEvent::DirectConversation(Some(
            DirectConversationView {
                to: "+15555550100".to_owned(),
                messages: Vec::new(),
                can_send: true,
            },
        )));
        assert_eq!(app.thread.open_thread_id, None);
    }

    #[test]
    fn thread_overlay_live_unsent_parent_and_inline_photo_click() {
        use crate::test_support::at;
        use tapback_core::session::{Body, ReplyView};

        let (mut app, backend) = app_with_images();
        app.on_session(SessionEvent::Link(LinkState::Connected));

        let mut bg = message(9, "background photo");
        bg.at = at("2026-12-09T13:59:00Z");
        let mut bg_photo = photo("bg.jpg");
        bg_photo.preview = PreviewState::Ready(PathBuf::from("/tmp/bg.jpg"));
        bg.attachments = vec![bg_photo];

        let mut parent = message(10, "withdrawn parent text");
        parent.at = at("2026-12-09T14:00:00Z");
        parent.thread_id = Some("M1".to_owned());
        parent.thread_reply_count = 1;

        let mut reply = mine(11, "reply with photo");
        reply.at = at("2026-12-09T14:00:10Z");
        reply.reply = Some(ReplyView::Quote("withdrawn parent text".to_owned()));
        reply.thread_id = Some("M1".to_owned());
        reply.thread_reply_count = 1;
        let mut r_photo = photo("reply.jpg");
        r_photo.preview = PreviewState::Ready(PathBuf::from("/tmp/reply.jpg"));
        reply.attachments = vec![r_photo];

        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![bg.clone(), parent.clone(), reply.clone()],
        ))));
        app.focus = Focus::Messages;
        app.message_cursor = Some(0);
        app.open_thread("M1".to_owned(), Some(MessageKey::Row(10)));

        draw(&mut app, 100, 30);
        finish_decodes(&mut app, &backend);
        draw(&mut app, 100, 30);
        assert_eq!(app.areas.photos, []);
        assert_eq!(app.areas.thread_photos.len(), 1);
        let (photo_rect, msg_id, idx) = app.areas.thread_photos[0];
        assert_eq!((msg_id, idx), (11, 0));

        // Clicking an inline photo inside the thread overlay opens it without leaking behind modal.
        assert_eq!(
            app.on_input(&click(photo_rect)),
            [Action::OpenAttachment {
                message_id: 11,
                index: 0,
            }]
        );
        assert_eq!(app.thread.cursor, 1);
        assert_eq!(app.message_cursor, Some(0));

        // Live unsend of the parent message keeps the thread open and hides withdrawn text.
        let mut unsent_parent = parent;
        unsent_parent.body = Body::Unsent;
        let mut reply_after = reply;
        reply_after.reply = Some(ReplyView::Unknown);
        app.on_session(SessionEvent::Conversation(Some(conversation(
            1,
            vec![bg, unsent_parent, reply_after],
        ))));
        assert_eq!(app.thread.open_thread_id.as_deref(), Some("M1"));

        let term = draw(&mut app, 100, 30);
        let rendered = screen(&term).join("\n");
        assert!(rendered.contains("message unsent"), "{rendered}");
        assert!(!rendered.contains("withdrawn parent text"), "{rendered}");
    }
}
