//! Drawing the window: the chat list on the left, the open chat over its compose box on the
//! right, and a status line along the bottom.

use std::ops::Range;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use tapback_core::session::{
    AttachmentState, ChatView, ConversationView, FailReason, LinkState, MessageKey, Notice,
};

use crate::app::{Activity, App, Areas, Focus};
use crate::wrap::{
    cells, cut, graphemes, line_cells, one_line, placeholder_lines, size, wrap_message,
};

/// The most rows the compose box grows to; a longer draft scrolls inside it.
const COMPOSE_ROWS: usize = 5;
const FOCUSED: Style = Style::new().fg(Color::Cyan);
const HINT: Style = Style::new().add_modifier(Modifier::DIM);
const UNREAD: Style = Style::new().fg(Color::Cyan);
const SELECTED: Style = Style::new().add_modifier(Modifier::REVERSED);
const SELECTED_ELSEWHERE: Style = Style::new().bg(Color::DarkGray);
const GOOD: Style = Style::new().fg(Color::Green);
const WAITING: Style = Style::new().fg(Color::Yellow);
const BAD: Style = Style::new().fg(Color::Red);
const GAP: &str = " · ";

/// Draws the window, and records in `app.areas` where its parts landed.
pub fn render(app: &mut App, frame: &mut Frame) {
    let [main, status] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(frame.area());
    let [list, right] = Layout::horizontal([
        Constraint::Length(list_width(main.width)),
        Constraint::Fill(1),
    ])
    .areas(main);
    let compose = compose_text(app, right.width.saturating_sub(2));
    let compose_height = to_u16(compose.rows.len().clamp(1, COMPOSE_ROWS) + 2);
    let [messages, compose_area] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(compose_height)]).areas(right);
    app.areas = Areas {
        list,
        messages,
        compose: compose_area,
        ..Areas::default()
    };
    draw_list(app, frame, list);
    draw_conversation(app, frame, messages);
    draw_compose(app, frame, compose_area, compose);
    frame.render_widget(status_line(app, usize::from(status.width)), status);
}

/// The chat list's width: three tenths of the window, at least 24 cells or half a narrow window,
/// at most 40.
fn list_width(width: u16) -> u16 {
    (width / 10 * 3).max(24.min(width / 2)).min(40)
}

fn pane(title: Option<String>, focused: bool) -> Block<'static> {
    let block = Block::bordered().border_style(if focused { FOCUSED } else { Style::new() });
    match title {
        Some(title) => block.title(title),
        None => block,
    }
}

fn row(area: Rect, offset: usize) -> Rect {
    Rect {
        y: area.y + to_u16(offset),
        height: 1,
        ..area
    }
}

fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

fn draw_list(app: &mut App, frame: &mut Frame, area: Rect) {
    let focused = app.focus == Focus::List;
    let block = pane(Some(" Chats ".to_owned()), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let rows = usize::from(inner.height);
    if rows == 0 || inner.width == 0 {
        return;
    }
    if app.chats.is_empty() {
        frame.render_widget(Line::styled("no chats yet", HINT), row(inner, 0));
        return;
    }
    // Scrolled no further than the list needs, and far enough to show the cursor.
    let cursor = app.chat_cursor.min(app.chats.len() - 1);
    let offset = app
        .list_offset
        .min(app.chats.len().saturating_sub(rows))
        .min(cursor)
        .max((cursor + 1).saturating_sub(rows));
    app.list_offset = offset;
    let now = (app.clock)();
    for (index, chat) in app.chats.iter().enumerate().skip(offset).take(rows) {
        let rect = row(inner, index - offset);
        frame.render_widget(
            chat_line(chat, usize::from(inner.width), now, &app.tz),
            rect,
        );
        if index == cursor {
            let style = if focused {
                SELECTED
            } else {
                SELECTED_ELSEWHERE
            };
            frame.buffer_mut().set_style(rect, style);
        }
        app.areas.chat_rows.push((rect, chat.id));
    }
}

/// A chat's row: the unread dot, the title cut to fit, and the time of its last message at the
/// right edge when there is room for it.
fn chat_line(chat: &ChatView, width: usize, now: Timestamp, tz: &TimeZone) -> Line<'static> {
    let dot = if chat.unread {
        Span::styled("● ", UNREAD)
    } else {
        Span::raw("  ")
    };
    let room = width.saturating_sub(2);
    let time = chat
        .last_message_at
        .map_or_default(|at| list_time(at, now, tz));
    let (title_room, time) = if !time.is_empty() && room > cells(&time) + 1 {
        (room - cells(&time) - 1, time)
    } else {
        (room, String::new())
    };
    let title = cut(&one_line(&chat.title), title_room);
    let pad = " ".repeat(room.saturating_sub(cells(&title) + cells(&time)));
    let title_style = if chat.unread {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    Line::from(vec![
        dot,
        Span::styled(title, title_style),
        Span::raw(pad),
        Span::styled(time, HINT),
    ])
}

/// When a chat's last message came: the time today, the weekday in the six days before, and
/// the date before that or for a time ahead of the clock.
fn list_time(at: Timestamp, now: Timestamp, tz: &TimeZone) -> String {
    let at = tz.to_datetime(at);
    let today = tz.to_datetime(now).date();
    let format = if at.date() == today {
        "%H:%M"
    } else if at.date() < today && at.date() >= today.saturating_sub(6.days()) {
        "%a"
    } else {
        "%Y-%m-%d"
    };
    at.strftime(format).to_string()
}

/// One row of the conversation, laid out before it is scrolled.
struct Row {
    line: Line<'static>,
    /// Where the row starts, in cells from the pane's left edge, and how wide it is drawn.
    x: u16,
    width: u16,
    /// The attachment a placeholder row opens: its message's id and its index on the message.
    opens: Option<(i64, usize)>,
}

impl Row {
    fn across(line: Line<'static>, width: u16) -> Row {
        Row {
            line,
            x: 0,
            width,
            opens: None,
        }
    }
}

fn draw_conversation(app: &mut App, frame: &mut Frame, area: Rect) {
    let reveal = std::mem::take(&mut app.reveal_cursor);
    let focused = app.focus == Focus::Messages;
    let Some(conversation) = &app.conversation else {
        app.newest_drawn = None;
        frame.render_widget(pane(None, focused), area);
        return;
    };
    let block = pane(
        Some(format!(" {} ", one_line(&conversation.title))),
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let (rows, spans) = conversation_rows(conversation, inner.width, &app.tz);
    let height = usize::from(inner.height);
    let total = rows.len();
    // The scroll counts rows up from the newest, so rows that came in below would push a view
    // scrolled up away from what is being read: it moves up by them instead. A view at the
    // bottom follows new messages.
    let arrived = app
        .newest_drawn
        .filter(|_| app.scroll_from_bottom > 0)
        .and_then(|key| conversation.messages.iter().position(|m| m.key == key))
        .and_then(|index| spans.get(index))
        .map_or(0, |span| total - span.end);
    app.newest_drawn = conversation.messages.last().map(|message| message.key);
    let mut scroll =
        (usize::from(app.scroll_from_bottom) + arrived).min(total.saturating_sub(height));
    if reveal && let Some(span) = app.message_cursor.and_then(|index| spans.get(index)) {
        scroll = revealing(span, total, height, scroll);
    }
    app.scroll_from_bottom = to_u16(scroll);
    let bottom = total - scroll;
    let top = bottom.saturating_sub(height);
    // Bottom-anchored: a conversation shorter than the pane sits on its lower edge.
    let first_y = inner.bottom() - to_u16(bottom - top);
    let selected = app
        .message_cursor
        .filter(|_| focused)
        .and_then(|index| spans.get(index));
    for (offset, (index, row)) in rows.iter().enumerate().skip(top).take(height).enumerate() {
        let rect = Rect::new(
            inner.x + row.x,
            first_y + to_u16(offset),
            row.width.min(inner.width.saturating_sub(row.x)),
            1,
        );
        frame.render_widget(&row.line, rect);
        if selected.is_some_and(|span| span.contains(&index)) {
            frame.buffer_mut().set_style(rect, SELECTED);
        }
        if let Some((message_id, attachment)) = row.opens {
            let hit = Rect {
                width: to_u16(line_cells(&row.line)).min(rect.width),
                ..rect
            };
            app.areas.placeholders.push((hit, message_id, attachment));
        }
    }
    for (index, span) in spans.iter().enumerate() {
        let (from, to) = (span.start.max(top), span.end.min(bottom));
        if from < to {
            let y = first_y + to_u16(from - top);
            let rect = Rect::new(inner.x, y, inner.width, to_u16(to - from));
            app.areas.message_rows.push((rect, index));
        }
    }
    app.areas.newest_on_screen = spans
        .last()
        .is_some_and(|span| span.end > top && span.end <= bottom);
    app.areas.oldest_on_screen = spans
        .first()
        .is_some_and(|span| span.start >= top && span.start < bottom);
}

/// The scroll that puts the rows `span` on screen, or its first rows when it is taller than the
/// pane, moving the view no further than that takes.
fn revealing(span: &Range<usize>, total: usize, height: usize, scroll: usize) -> usize {
    let bottom = total - scroll;
    let top = bottom.saturating_sub(height);
    if span.start < top || span.len() > height {
        total.saturating_sub(span.start + height)
    } else if span.end > bottom {
        total - span.end
    } else {
        scroll
    }
}

/// The conversation's rows at `width` cells, oldest first, and the rows each message takes.
fn conversation_rows(
    conversation: &ConversationView,
    width: u16,
    tz: &TimeZone,
) -> (Vec<Row>, Vec<Range<usize>>) {
    let mut rows = Vec::new();
    let mut spans = Vec::with_capacity(conversation.messages.len());
    if conversation.loading_older {
        let loading = cut("loading older messages…", usize::from(width));
        rows.push(Row::across(Line::styled(loading, HINT).centered(), width));
    }
    // A fifth of the pane is left over, so that the user's messages, on the right, and others',
    // on the left, read apart.
    let wrap_width = width - width / 5;
    let mut last_day = None;
    for message in &conversation.messages {
        if !rows.is_empty() {
            rows.push(Row::across(Line::default(), width));
        }
        let day = tz.to_datetime(message.at).date();
        if last_day != Some(day) {
            rows.push(Row::across(separator(day, width), width));
            last_day = Some(day);
        }
        let mut lines = wrap_message(message, wrap_width, conversation.is_group);
        // A message always has a row, so a cursor on it has somewhere to be.
        if lines.is_empty() {
            lines.push(Line::default());
        }
        let placeholders = placeholder_lines(message, conversation.is_group);
        let right_aligned = |line: &Line| line.alignment == Some(Alignment::Right);
        let block = lines
            .iter()
            .filter(|line| !right_aligned(line))
            .map(line_cells)
            .max()
            .unwrap_or(0);
        let block_x = if message.from_me {
            usize::from(width).saturating_sub(block)
        } else {
            0
        };
        let start = rows.len();
        for (number, line) in lines.into_iter().enumerate() {
            let (x, line_width) = if right_aligned(&line) {
                let wide = line_cells(&line);
                (usize::from(width).saturating_sub(wide), wide)
            } else {
                (block_x, block)
            };
            let opens = match message.key {
                MessageKey::Row(id) if placeholders.contains(&number) => {
                    Some((id, number - placeholders.start))
                }
                _ => None,
            };
            rows.push(Row {
                line,
                x: to_u16(x),
                width: to_u16(line_width),
                opens,
            });
        }
        spans.push(start..rows.len());
    }
    (rows, spans)
}

fn separator(day: Date, width: u16) -> Line<'static> {
    let text = format!("── {} ──", day.strftime("%a, %b %-d, %Y"));
    Line::styled(cut(&text, usize::from(width)), HINT).centered()
}

/// What the compose box shows.
struct Compose {
    rows: Vec<Line<'static>>,
    /// The cursor's row and column; `None` while the box takes no text.
    cursor: Option<(usize, u16)>,
}

impl Compose {
    fn hint(text: &str) -> Compose {
        Compose {
            rows: vec![Line::styled(text.to_owned(), HINT)],
            cursor: None,
        }
    }
}

fn compose_text(app: &App, width: u16) -> Compose {
    let Some(conversation) = &app.conversation else {
        return Compose::hint(if app.mouse {
            "Enter or a click on a chat opens it"
        } else {
            "Enter on a chat opens it"
        });
    };
    if !conversation.can_send {
        return Compose::hint(if app.read_only {
            "read-only"
        } else {
            match app.link {
                LinkState::Connecting => "connecting…",
                // Only r starts a failed link again: it is not on its way back.
                LinkState::Failed { .. } => "not connected",
                LinkState::Connected | LinkState::Reconnecting { .. } => "reconnecting…",
            }
        });
    }
    let draft = app.drafts.get(&conversation.chat_id);
    let (text, cursor) = draft.map_or(("", 0), |draft| (draft.text(), draft.cursor()));
    if text.is_empty() {
        return Compose {
            cursor: Some((0, 0)),
            ..Compose::hint("Enter sends · Alt-Enter or Ctrl-J starts a new line")
        };
    }
    let (rows, cursor) = lay_out_draft(text, cursor, usize::from(width));
    Compose {
        rows: rows.into_iter().map(Line::from).collect(),
        cursor: Some(cursor),
    }
}

/// A draft in rows of at most `width` cells, broken at its line breaks and between graphemes, and
/// the row and column of the cursor at byte `cursor`.
fn lay_out_draft(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, u16)) {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut column = 0;
    let mut at = None;
    let mut offset = 0;
    for (number, line) in text.split('\n').enumerate() {
        if number > 0 {
            rows.push(std::mem::take(&mut current));
            column = 0;
        }
        for (start, grapheme, wide) in graphemes(line) {
            if column > 0 && column + wide > width {
                rows.push(std::mem::take(&mut current));
                column = 0;
            }
            if at.is_none() && cursor <= offset + start {
                at = Some((rows.len(), column));
            }
            current.push_str(grapheme);
            column += wide;
        }
        if at.is_none() && cursor <= offset + line.len() {
            at = Some((rows.len(), column));
        }
        offset += line.len() + 1;
    }
    rows.push(current);
    let (row, column) = at.unwrap_or((rows.len() - 1, column));
    (rows, (row, to_u16(column)))
}

fn draw_compose(app: &App, frame: &mut Frame, area: Rect, compose: Compose) {
    let focused = app.focus == Focus::Compose;
    let block = pane(None, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let height = usize::from(inner.height);
    if height == 0 || inner.width == 0 {
        return;
    }
    // A draft taller than the box shows the rows that end at the cursor's.
    let cursor_row = compose.cursor.map_or(0, |(row, _)| row);
    let first = (cursor_row + 1).saturating_sub(height);
    for (offset, line) in compose
        .rows
        .into_iter()
        .skip(first)
        .take(height)
        .enumerate()
    {
        frame.render_widget(line, row(inner, offset));
    }
    if focused && let Some((cursor_row, column)) = compose.cursor {
        // A cursor after a full row's last cell would land on the border: it stays on that cell.
        let x = inner.x + column.min(inner.width - 1);
        let y = inner.y + to_u16(cursor_row - first);
        frame.set_cursor_position(Position::new(x, y));
    }
}

/// The link's state, then the notice that matters most with the time it came, then the
/// attachment being opened if there is room left for it; cut to `width` cells.
fn status_line(app: &App, width: usize) -> Line<'static> {
    let mut spans = vec![link_span(app)];
    let pressing = [
        Notice::DatabaseUnavailable,
        Notice::SendBlocked,
        Notice::ContactsUnavailable,
    ]
    .into_iter()
    .find_map(|kind| app.notices.iter().find(|(notice, _)| *notice == kind));
    if let Some(&(notice, at)) = pressing {
        let time = app.tz.to_datetime(at).strftime("%H:%M");
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(
            format!("{time} {}", notice_text(notice)),
            WAITING,
        ));
    }
    if let Some(activity) = &app.activity {
        let text = activity_text(activity);
        let used: usize = spans.iter().map(|span| cells(&span.content)).sum();
        if used + cells(GAP) + cells(&text) <= width {
            spans.push(Span::raw(GAP));
            spans.push(Span::raw(text));
        }
    }
    fit(spans, width)
}

/// `spans` cut to `width` cells, the last one shown ending in "…" when it was cut.
fn fit(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut room = width;
    let mut kept = Vec::new();
    for span in spans {
        let wide = cells(&span.content);
        if wide > room {
            kept.push(Span::styled(cut(&span.content, room), span.style));
            break;
        }
        room -= wide;
        kept.push(span);
    }
    Line::from(kept)
}

fn link_span(app: &App) -> Span<'static> {
    match &app.link {
        LinkState::Connecting => Span::styled("connecting…", WAITING),
        LinkState::Connected => Span::styled("connected", GOOD),
        // Short enough that the database notice still fits beside it in 80 columns.
        LinkState::Reconnecting { .. } => match app.retry_at {
            Some(at) => Span::styled(
                format!(
                    "reconnecting at {}, r: now",
                    app.tz.to_datetime(at).strftime("%H:%M:%S")
                ),
                WAITING,
            ),
            None => Span::styled("reconnecting…", WAITING),
        },
        LinkState::Failed { reason } => Span::styled(
            format!(
                "{} · r to retry",
                failure(reason, app.imsg_location.as_deref())
            ),
            BAD,
        ),
    }
}

fn failure(reason: &FailReason, imsg: Option<&str>) -> String {
    match reason {
        FailReason::MissingMethod(method) => {
            format!("imsg lacks {}, a method tapback needs", one_line(method))
        }
        FailReason::Incompatible { method } => format!(
            "imsg refused tapback's {} request: it speaks another version",
            one_line(method)
        ),
        FailReason::ImsgNotFound => imsg.map_or_else(
            || "imsg not found".to_owned(),
            |at| format!("imsg not found at {}", one_line(at)),
        ),
        FailReason::SshNotFound => "ssh is not installed".to_owned(),
        // ssh says why it gave up on its last line.
        FailReason::SshRefused { detail } => detail
            .iter()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map_or_else(
                || "ssh could not connect".to_owned(),
                |line| format!("ssh failed: {}", one_line(line.trim())),
            ),
    }
}

fn notice_text(notice: Notice) -> &'static str {
    match notice {
        // An unreadable database usually means imsg lacks Full Disk Access, which the user can
        // grant; the advice must fit beside the link's state in 80 columns.
        Notice::DatabaseUnavailable => "database unreadable (Full Disk Access?)",
        Notice::SendBlocked => "send lane blocked; restarting the link",
        Notice::ContactsUnavailable => "contact names did not load; showing handles",
    }
}

fn activity_text(activity: &Activity) -> String {
    let name = one_line(&activity.name);
    match &activity.state {
        AttachmentState::Fetching { done: 0, .. } => format!("opening {name}…"),
        AttachmentState::Fetching {
            done,
            total: Some(total),
        } if *total > 0 => {
            let percent = (done.saturating_mul(100) / total).min(100);
            format!("copying {name} {percent}%")
        }
        AttachmentState::Fetching { done, .. } => format!("copying {name} {}", size(*done)),
        AttachmentState::Opened => format!("opened {name}"),
        AttachmentState::Failed(error) => format!("{name}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use jiff::tz::{self, TimeZone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::{Margin, Position, Rect};
    use ratatui::style::Modifier;
    use tapback_core::attach::AttachError;
    use tapback_core::session::{
        AttachmentKind, AttachmentState, AttachmentView, Event, FailReason, LinkState, Notice,
        PreviewState, ReactionCount, SendState,
    };

    use super::{lay_out_draft, list_time, status_line};
    use crate::app::{App, Focus};
    use crate::compose::Draft;
    use crate::test_support::{
        app, at, chat, conversation, draw, message, mine, now, photo, screen, text_in,
    };
    use crate::wrap::cells;

    /// The text inside a pane's border, a string per row.
    fn inside(terminal: &Terminal<TestBackend>, pane: Rect) -> Vec<String> {
        text_in(terminal, pane.inner(Margin::new(1, 1)))
    }

    /// The status line's text, with room for all of it.
    fn status(app: &App) -> String {
        status_line(app, 1_000)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// Opens a chat of that many one-line messages.
    fn many(app: &mut App, count: i64) {
        let messages = (1..=count)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        app.on_session(Event::Conversation(Some(conversation(1, messages))));
    }

    /// A chat list, an open chat with something of each kind in it, and a draft.
    fn seeded() -> App {
        let mut app = app();
        let mut unread = chat(1, "Avery Example");
        unread.unread = true;
        let chats = vec![unread, chat(2, "Book Club"), chat(3, "Casey Example")];
        app.on_session(Event::Chats(chats));
        let mut with_photo = message(11, "look at this");
        with_photo.attachments = vec![AttachmentView {
            kind: AttachmentKind::Photo,
            name: "IMG_0001.HEIC".to_owned(),
            bytes: Some(2_100_000),
            preview: PreviewState::None,
        }];
        with_photo.reactions = vec![ReactionCount {
            kind: "love".to_owned(),
            count: 2,
            mine: false,
        }];
        let mut sending = mine(12, "on my way 👩‍👩‍👧‍👦 漢字かな");
        sending.send_state = Some(SendState::Sending);
        let messages = vec![message(10, "hello there"), with_photo, sending];
        app.on_session(Event::Conversation(Some(conversation(1, messages))));
        app.drafts.insert(1, Draft::with_text("draft text", 5));
        app
    }

    #[test]
    fn draws_list_and_conversation() {
        let mut app = seeded();
        let terminal = draw(&mut app, 100, 20);
        let whole = screen(&terminal).join("\n");
        for shown in [
            "Avery Example",
            "Book Club",
            "Casey Example",
            "15:00",
            "hello there",
            "[photo IMG_0001.HEIC · 2.1 MB]",
            "❤ 2",
            "sending…",
            "draft text",
            "connecting…",
        ] {
            assert!(whole.contains(shown), "{shown} missing from\n{whole}");
        }
        let list = inside(&terminal, app.areas.list);
        let dotted: Vec<&String> = list.iter().filter(|row| row.contains('●')).collect();
        assert_eq!(dotted.len(), 1, "{list:#?}");
        assert!(dotted[0].contains("Avery Example"), "{list:#?}");
    }

    #[test]
    fn renders_in_a_tiny_terminal() {
        for (width, height) in [(20, 5), (1, 1), (2, 3), (12, 4), (40, 2), (0, 0)] {
            for focus in [Focus::List, Focus::Messages, Focus::Compose] {
                let mut app = seeded();
                app.focus = focus;
                app.message_cursor = Some(1);
                app.reveal_cursor = true;
                app.scroll_from_bottom = u16::MAX;
                draw(&mut app, width, height);
            }
        }
    }

    #[test]
    fn send_states_are_labelled() {
        let mut app = app();
        let messages = [
            SendState::Sending,
            SendState::Sent,
            SendState::NotSent,
            SendState::MaybeSent,
        ]
        .into_iter()
        .zip(1..)
        .map(|(state, id)| {
            let mut view = mine(id, &format!("note {id}"));
            view.send_state = Some(state);
            view
        })
        .collect();
        app.on_session(Event::Conversation(Some(conversation(1, messages))));
        let terminal = draw(&mut app, 120, 30);
        let pane = inside(&terminal, app.areas.messages);
        for label in [
            "sending…",
            "sent",
            "not sent",
            "may not have sent — check your phone",
        ] {
            assert!(
                pane.iter().any(|row| row.trim() == label),
                "{label} missing from {pane:#?}"
            );
        }
    }

    #[test]
    fn areas_cover_rows_and_placeholders() {
        let mut app = app();
        let chats = (1..=6).map(|id| chat(id, &format!("Chat {id}"))).collect();
        app.on_session(Event::Chats(chats));
        let mut two = message(10, "two photos");
        two.attachments = vec![photo("a.jpg"), photo("b.jpg")];
        let mut one = message(11, "");
        one.attachments = vec![photo("c.jpg")];
        app.on_session(Event::Conversation(Some(conversation(1, vec![two, one]))));
        let terminal = draw(&mut app, 100, 20);

        let ids: Vec<i64> = app.areas.chat_rows.iter().map(|(_, id)| *id).collect();
        assert_eq!(ids, [1, 2, 3, 4, 5, 6]);
        for (rect, id) in &app.areas.chat_rows {
            assert_eq!(rect.height, 1);
            assert!(app.areas.list.contains(rect.as_position()));
            assert!(text_in(&terminal, *rect)[0].contains(&format!("Chat {id}")));
        }
        let opens: Vec<(i64, usize)> = app
            .areas
            .placeholders
            .iter()
            .map(|(_, id, index)| (*id, *index))
            .collect();
        assert_eq!(opens, [(10, 0), (10, 1), (11, 0)]);
        for ((rect, _, _), name) in app.areas.placeholders.iter().zip(["a", "b", "c"]) {
            assert_eq!(
                text_in(&terminal, *rect),
                [format!("[photo {name}.jpg · 1 KB]")]
            );
        }
        let messages: Vec<usize> = app.areas.message_rows.iter().map(|(_, i)| *i).collect();
        assert_eq!(messages, [0, 1]);
        assert!(app.areas.compose.y > app.areas.messages.y);

        // A list longer than its pane: a rect for each row that fits.
        draw(&mut app, 100, 6);
        let rows = usize::from(app.areas.list.height - 2);
        assert_eq!(app.areas.chat_rows.len(), rows);
    }

    #[test]
    fn the_list_keeps_its_cursor_on_screen() {
        let mut app = app();
        let chats = (1..=30).map(|id| chat(id, &format!("Chat {id}"))).collect();
        app.on_session(Event::Chats(chats));
        app.chat_cursor = 25;
        let terminal = draw(&mut app, 80, 10);
        let (rect, _) = app
            .areas
            .chat_rows
            .iter()
            .find(|(_, id)| *id == 26)
            .copied()
            .expect("the selected chat on screen");
        let cell = &terminal.backend().buffer()[rect.as_position()];
        assert!(cell.modifier.contains(Modifier::REVERSED));
        app.chat_cursor = 0;
        draw(&mut app, 80, 10);
        assert_eq!(app.areas.chat_rows[0].1, 1);
    }

    #[test]
    fn list_times_say_today_a_weekday_or_the_date() {
        let utc = TimeZone::UTC;
        for (when, shown) in [
            ("2026-12-09T08:30:00Z", "08:30"),
            ("2026-12-07T10:00:00Z", "Mon"),
            ("2026-12-03T10:00:00Z", "Thu"),
            ("2026-12-02T10:00:00Z", "2026-12-02"),
            ("2025-06-01T10:00:00Z", "2025-06-01"),
            ("2026-12-10T10:00:00Z", "2026-12-10"),
        ] {
            assert_eq!(list_time(at(when), now(), &utc), shown, "{when}");
        }
        // The day is the zone's: eight hours west, 05:00 UTC is the evening before.
        let west = TimeZone::fixed(tz::offset(-8));
        assert_eq!(list_time(at("2026-12-09T05:00:00Z"), now(), &west), "Tue");
    }

    #[test]
    fn long_titles_are_cut_to_their_row() {
        let mut app = app();
        let chats = vec![
            chat(1, "A group whose name runs far past the list"),
            chat(2, "Next"),
        ];
        app.on_session(Event::Chats(chats));
        let terminal = draw(&mut app, 60, 10);
        let list = inside(&terminal, app.areas.list);
        assert!(list[0].starts_with("  A group"), "{list:#?}");
        assert!(list[0].contains('…'), "{list:#?}");
        assert!(list[0].ends_with("15:00"), "{list:#?}");
        assert!(list[1].contains("Next"), "{list:#?}");
    }

    #[test]
    fn the_status_line_spells_out_the_link() {
        let mut app = app();
        app.imsg_location = Some("/opt/homebrew/bin/imsg on mac.example.com".to_owned());
        let failed = |reason: FailReason| LinkState::Failed { reason };
        let refused = |detail: &[&str]| FailReason::SshRefused {
            detail: detail.iter().map(|line| (*line).to_owned()).collect(),
        };
        for (link, shown) in [
            (LinkState::Connecting, "connecting…"),
            (LinkState::Connected, "connected"),
            (
                LinkState::Reconnecting {
                    attempt: 3,
                    retry_in: Duration::ZERO,
                },
                "reconnecting…",
            ),
            (
                LinkState::Reconnecting {
                    attempt: 2,
                    retry_in: Duration::from_secs(4),
                },
                "reconnecting at 15:00:04, r: now",
            ),
            (
                failed(FailReason::MissingMethod("send".to_owned())),
                "imsg lacks send, a method tapback needs · r to retry",
            ),
            (
                failed(FailReason::Incompatible {
                    method: "watch.subscribe".to_owned(),
                }),
                "imsg refused tapback's watch.subscribe request: it speaks another version · \
                 r to retry",
            ),
            (
                failed(FailReason::ImsgNotFound),
                "imsg not found at /opt/homebrew/bin/imsg on mac.example.com · r to retry",
            ),
            (
                failed(FailReason::SshNotFound),
                "ssh is not installed · r to retry",
            ),
            (
                failed(refused(&[
                    "debug1: a",
                    "Permission denied (publickey).",
                    " ",
                ])),
                "ssh failed: Permission denied (publickey). · r to retry",
            ),
            (failed(refused(&[])), "ssh could not connect · r to retry"),
        ] {
            app.on_session(Event::Link(link));
            assert_eq!(status(&app), shown);
        }
        app.imsg_location = None;
        app.on_session(Event::Link(failed(FailReason::ImsgNotFound)));
        assert_eq!(status(&app), "imsg not found · r to retry");
        let terminal = draw(&mut app, 100, 10);
        assert!(screen(&terminal)[9].starts_with("imsg not found · r to retry"));
    }

    #[test]
    fn notices_follow_the_link_state() {
        for (notice, shown) in [
            (
                Notice::DatabaseUnavailable,
                "database unreadable (Full Disk Access?)",
            ),
            (
                Notice::SendBlocked,
                "send lane blocked; restarting the link",
            ),
            (
                Notice::ContactsUnavailable,
                "contact names did not load; showing handles",
            ),
        ] {
            let mut app = app();
            app.on_session(Event::Link(LinkState::Connected));
            app.on_session(Event::Notice(notice));
            assert_eq!(status(&app), format!("connected · 15:00 {shown}"));
            // The time is read in the window's zone.
            app.tz = TimeZone::fixed(tz::offset(-8));
            assert_eq!(status(&app), format!("connected · 07:00 {shown}"));
        }
    }

    #[test]
    fn the_most_pressing_notice_shows() {
        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::Notice(Notice::ContactsUnavailable));
        app.on_session(Event::Notice(Notice::SendBlocked));
        assert!(
            status(&app).contains("send lane blocked"),
            "{}",
            status(&app)
        );
        app.on_session(Event::Notice(Notice::DatabaseUnavailable));
        // A later, lesser notice does not hide the database's advice.
        app.on_session(Event::Notice(Notice::ContactsUnavailable));
        assert!(
            status(&app).contains("Full Disk Access"),
            "{}",
            status(&app)
        );
        // A link that is back clears the database's and the send lane's; the contacts' stays.
        app.on_session(Event::Link(LinkState::Connected));
        assert_eq!(
            status(&app),
            "connected · 15:00 contact names did not load; showing handles"
        );
    }

    #[test]
    fn the_next_try_is_the_clock_time_when_the_event_came() {
        let mut app = app();
        app.tz = TimeZone::fixed(tz::offset(-8));
        app.on_session(Event::Link(LinkState::Reconnecting {
            attempt: 5,
            retry_in: Duration::from_secs(90),
        }));
        // A later frame shows the same time: the window redraws only on events.
        app.clock = || at("2026-12-09T15:01:00Z");
        assert!((app.clock)() > now());
        assert_eq!(status(&app), "reconnecting at 07:01:30, r: now");
    }

    #[test]
    fn attachment_activity_follows_the_link_and_any_notice() {
        let mut app = app();
        let mut files = message(10, "");
        files.attachments = vec![photo("a.jpg"), photo("b.pdf")];
        app.on_session(Event::Conversation(Some(conversation(1, vec![files]))));
        app.on_session(Event::Link(LinkState::Connected));
        let mut show = |index, state| {
            app.on_session(Event::Attachment {
                message_id: 10,
                index,
                state,
            });
            status(&app)
        };
        let fetching = |done, total| AttachmentState::Fetching { done, total };
        assert_eq!(
            show(0, fetching(0, Some(100))),
            "connected · opening a.jpg…"
        );
        assert_eq!(
            show(0, fetching(42, Some(100))),
            "connected · copying a.jpg 42%"
        );
        assert_eq!(
            show(0, fetching(1_500, None)),
            "connected · copying a.jpg 2 KB"
        );
        assert_eq!(show(0, AttachmentState::Opened), "connected · opened a.jpg");
        // The newest replaces it.
        assert_eq!(
            show(1, AttachmentState::Failed(AttachError::Missing)),
            "connected · b.pdf: the file is gone from the Mac"
        );
        app.on_session(Event::Notice(Notice::SendBlocked));
        assert_eq!(
            status(&app),
            "connected · 15:00 send lane blocked; restarting the link · b.pdf: the file is gone \
             from the Mac"
        );
    }

    #[test]
    fn the_database_advice_fits_in_80_columns_while_reconnecting() {
        let mut app = app();
        let mut with_photo = message(10, "");
        with_photo.attachments = vec![photo("IMG_0001.HEIC")];
        app.on_session(Event::Conversation(Some(conversation(1, vec![with_photo]))));
        app.on_session(Event::Attachment {
            message_id: 10,
            index: 0,
            state: AttachmentState::Opened,
        });
        app.on_session(Event::Notice(Notice::DatabaseUnavailable));
        app.on_session(Event::Link(LinkState::Reconnecting {
            attempt: 12,
            retry_in: Duration::from_secs(30),
        }));
        let terminal = draw(&mut app, 80, 24);
        // The attachment gives way to the advice.
        assert_eq!(
            screen(&terminal)[23],
            "reconnecting at 15:00:30, r: now · 15:00 database unreadable (Full Disk Access?)"
        );
        // It comes back where there is room for it.
        let terminal = draw(&mut app, 120, 24);
        let last = &screen(&terminal)[23];
        assert!(
            last.trim_end().ends_with("Access?) · opened IMG_0001.HEIC"),
            "{last}"
        );
    }

    #[test]
    fn a_narrow_status_line_is_cut_to_fit() {
        let mut app = app();
        app.on_session(Event::Notice(Notice::DatabaseUnavailable));
        let text: String = status_line(&app, 30)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(cells(&text), 30, "{text}");
        assert!(text.starts_with("connecting… · 15:00 database"), "{text}");
        assert!(text.ends_with('…'), "{text}");
    }

    #[test]
    fn compose_says_why_it_cannot_send() {
        let compose = |app: &mut App| {
            let terminal = draw(app, 80, 12);
            inside(&terminal, app.areas.compose)[0].trim().to_owned()
        };
        let mut app = app();
        assert_eq!(compose(&mut app), "Enter or a click on a chat opens it");
        app.mouse = false;
        assert_eq!(compose(&mut app), "Enter on a chat opens it");
        let mut closed = conversation(1, vec![message(10, "hi")]);
        closed.can_send = false;
        app.on_session(Event::Conversation(Some(closed)));
        assert_eq!(compose(&mut app), "connecting…");
        app.on_session(Event::Link(LinkState::Reconnecting {
            attempt: 1,
            retry_in: Duration::ZERO,
        }));
        assert_eq!(compose(&mut app), "reconnecting…");
        app.on_session(Event::Link(LinkState::Failed {
            reason: FailReason::SshNotFound,
        }));
        assert_eq!(compose(&mut app), "not connected");
        app.read_only = true;
        assert_eq!(compose(&mut app), "read-only");
    }

    #[test]
    fn compose_draws_the_draft_and_its_cursor() {
        let mut app = app();
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![message(10, "hi")],
        ))));
        let terminal = draw(&mut app, 80, 12);
        assert_eq!(
            inside(&terminal, app.areas.compose)[0].trim(),
            "Enter sends · Alt-Enter or Ctrl-J starts a new line"
        );
        app.drafts.insert(1, Draft::with_text("hello there", 5));
        app.focus = Focus::Compose;
        let mut terminal = draw(&mut app, 80, 12);
        assert_eq!(
            inside(&terminal, app.areas.compose)[0].trim(),
            "hello there"
        );
        let compose = app.areas.compose;
        terminal
            .backend_mut()
            .assert_cursor_position(Position::new(compose.x + 6, compose.y + 1));
    }

    #[test]
    fn a_long_draft_wraps_between_graphemes() {
        let (rows, _) = lay_out_draft("abcdefgh\nij", 0, 4);
        assert_eq!(rows, ["abcd", "efgh", "ij"]);
        for (cursor, at) in [
            (0, (0, 0)),
            (3, (0, 3)),
            (4, (1, 0)),
            (8, (1, 4)),
            (9, (2, 0)),
            (11, (2, 2)),
        ] {
            assert_eq!(lay_out_draft("abcdefgh\nij", cursor, 4).1, at, "{cursor}");
        }
        let wide = lay_out_draft("漢字か", 6, 5);
        assert_eq!(wide, (vec!["漢字".to_owned(), "か".to_owned()], (1, 0)));
        assert_eq!(lay_out_draft("", 0, 5), (vec![String::new()], (0, 0)));
    }

    #[test]
    fn a_tall_draft_scrolls_to_its_cursor() {
        let mut app = app();
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![message(10, "hi")],
        ))));
        let text = (1..=8)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.drafts.insert(1, Draft::with_text(&text, text.len()));
        app.focus = Focus::Compose;
        let mut terminal = draw(&mut app, 80, 20);
        let shown = inside(&terminal, app.areas.compose);
        assert_eq!(shown.len(), 5);
        assert_eq!(shown[0].trim(), "line 4");
        assert_eq!(shown[4].trim(), "line 8");
        let compose = app.areas.compose;
        terminal
            .backend_mut()
            .assert_cursor_position(Position::new(compose.x + 7, compose.y + 5));
    }

    #[test]
    fn day_separators_mark_each_new_date() {
        let mut app = app();
        let mut earlier = message(10, "the day before");
        earlier.at = at("2026-12-08T09:00:00Z");
        let messages = vec![earlier, message(11, "first"), message(12, "second")];
        app.on_session(Event::Conversation(Some(conversation(1, messages))));
        let terminal = draw(&mut app, 100, 30);
        let pane = inside(&terminal, app.areas.messages).join("\n");
        assert_eq!(pane.matches("── Tue, Dec 8, 2026 ──").count(), 1, "{pane}");
        assert_eq!(pane.matches("── Wed, Dec 9, 2026 ──").count(), 1, "{pane}");
    }

    #[test]
    fn mine_sits_right_and_theirs_left() {
        let mut app = app();
        let messages = vec![message(10, "from them"), mine(11, "from me")];
        app.on_session(Event::Conversation(Some(conversation(1, messages))));
        let terminal = draw(&mut app, 100, 20);
        let pane = inside(&terminal, app.areas.messages);
        assert!(
            pane.iter().any(|row| row.starts_with("from them")),
            "{pane:#?}"
        );
        assert!(pane.iter().any(|row| row.ends_with("from me")), "{pane:#?}");
    }

    #[test]
    fn group_chats_name_the_sender() {
        let mut app = app();
        let mut group = conversation(1, vec![message(10, "hello all")]);
        group.is_group = true;
        app.on_session(Event::Conversation(Some(group)));
        let terminal = draw(&mut app, 100, 20);
        let pane = inside(&terminal, app.areas.messages);
        assert!(
            pane.iter().any(|row| row.trim() == "Avery Example"),
            "{pane:#?}"
        );
    }

    #[test]
    fn a_short_conversation_sits_at_the_bottom() {
        let mut app = app();
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![message(10, "only one")],
        ))));
        app.scroll_from_bottom = 500;
        let terminal = draw(&mut app, 100, 20);
        let pane = inside(&terminal, app.areas.messages);
        assert_eq!(pane.last().map(|row| row.trim()), Some("only one"));
        assert_eq!(pane[0].trim(), "");
        assert_eq!(app.scroll_from_bottom, 0);
        assert!(app.areas.newest_on_screen);
        assert!(app.areas.oldest_on_screen);
    }

    #[test]
    fn scrolling_up_reaches_the_oldest_message() {
        let mut app = app();
        many(&mut app, 30);
        draw(&mut app, 100, 20);
        assert!(app.areas.newest_on_screen);
        assert!(!app.areas.oldest_on_screen);
        assert_eq!(app.areas.message_rows.last().map(|(_, i)| *i), Some(29));
        app.scroll_from_bottom = u16::MAX;
        draw(&mut app, 100, 20);
        assert!(!app.areas.newest_on_screen);
        assert!(app.areas.oldest_on_screen);
        assert_eq!(app.areas.message_rows[0].1, 0);
        assert!(app.scroll_from_bottom < u16::MAX, "clamped to the content");
    }

    #[test]
    fn a_scrolled_up_view_stays_put_as_messages_arrive_below() {
        let mut app = app();
        many(&mut app, 30);
        app.scroll_from_bottom = 6;
        let before = inside(&draw(&mut app, 100, 20), app.areas.messages);
        many(&mut app, 32);
        let after = inside(&draw(&mut app, 100, 20), app.areas.messages);
        assert_eq!(after, before);
        // Each new message brings a blank row and its line.
        assert_eq!(app.scroll_from_bottom, 6 + 4);
        assert!(!app.areas.newest_on_screen);
        // Older messages come in above, which moves nothing.
        app.on_session(Event::Conversation(Some(conversation(
            1,
            (-4..=32)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        ))));
        let older = inside(&draw(&mut app, 100, 20), app.areas.messages);
        assert_eq!((older, app.scroll_from_bottom), (before, 10));
    }

    #[test]
    fn a_view_at_the_bottom_follows_new_messages() {
        let mut app = app();
        many(&mut app, 30);
        draw(&mut app, 100, 20);
        many(&mut app, 32);
        let terminal = draw(&mut app, 100, 20);
        let pane = inside(&terminal, app.areas.messages);
        assert_eq!(pane.last().map(|row| row.trim()), Some("message 32"));
        assert_eq!(app.scroll_from_bottom, 0);
        assert!(app.areas.newest_on_screen);
    }

    #[test]
    fn revealing_the_cursor_scrolls_its_message_on_screen() {
        let mut app = app();
        many(&mut app, 30);
        app.message_cursor = Some(2);
        app.reveal_cursor = true;
        draw(&mut app, 100, 20);
        assert!(!app.reveal_cursor);
        let (rect, _) = app
            .areas
            .message_rows
            .iter()
            .find(|(_, i)| *i == 2)
            .copied()
            .expect("the selected message on screen");
        assert_eq!(
            rect.y,
            app.areas.messages.y + 1,
            "scrolled no further than needed"
        );
        app.message_cursor = Some(29);
        app.reveal_cursor = true;
        draw(&mut app, 100, 20);
        assert_eq!(app.scroll_from_bottom, 0);
        // A message already on screen leaves the view where it is.
        app.scroll_from_bottom = 3;
        app.message_cursor = Some(27);
        app.reveal_cursor = true;
        draw(&mut app, 100, 20);
        assert_eq!(app.scroll_from_bottom, 3);

        // A message taller than the pane shows its top.
        let rows = (1..=40).map(|n| format!("row {n}")).collect::<Vec<_>>();
        let messages = vec![message(31, &rows.join("\n")), message(32, "after")];
        app.on_session(Event::Conversation(Some(conversation(2, messages))));
        app.message_cursor = Some(0);
        app.reveal_cursor = true;
        let terminal = draw(&mut app, 100, 20);
        assert_eq!(inside(&terminal, app.areas.messages)[0].trim(), "row 1");
    }

    #[test]
    fn a_message_with_nothing_to_draw_still_takes_a_row() {
        let mut app = app();
        let messages = vec![message(10, "   "), message(11, "after")];
        app.on_session(Event::Conversation(Some(conversation(1, messages))));
        draw(&mut app, 100, 20);
        let shown: Vec<usize> = app.areas.message_rows.iter().map(|(_, i)| *i).collect();
        assert_eq!(shown, [0, 1]);
    }

    #[test]
    fn older_messages_loading_show_at_the_top() {
        let mut app = app();
        let mut loading = conversation(1, vec![message(10, "hi")]);
        loading.has_older = true;
        loading.loading_older = true;
        app.on_session(Event::Conversation(Some(loading)));
        let terminal = draw(&mut app, 100, 20);
        let pane = inside(&terminal, app.areas.messages);
        assert!(
            pane.iter()
                .any(|row| row.trim() == "loading older messages…"),
            "{pane:#?}"
        );
    }

    #[test]
    fn the_selected_message_stands_out_while_the_messages_have_focus() {
        let mut app = app();
        many(&mut app, 3);
        app.message_cursor = Some(1);
        let selected = |app: &mut App| {
            let terminal = draw(app, 100, 20);
            let (rect, index) = app.areas.message_rows[1];
            assert_eq!(index, 1);
            let first = Position::new(app.areas.messages.x + 1, rect.y);
            terminal.backend().buffer()[first]
                .modifier
                .contains(Modifier::REVERSED)
        };
        assert!(!selected(&mut app));
        app.focus = Focus::Messages;
        assert!(selected(&mut app));
    }
}
