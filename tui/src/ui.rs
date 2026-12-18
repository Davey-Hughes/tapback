//! Drawing the window: the chat list on the left, the open chat over its compose box on the
//! right, and a status line along the bottom.

use std::ops::Range;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding};
use tapback_core::config::MessageStyle;
use tapback_core::session::{
    AttachmentKind, AttachmentState, Body, ChatView, ConversationView, FailReason, LinkState,
    MessageKey, MessageView, Notice, SearchHitView,
};

use crate::app::{
    Activity, ActivityState, App, Areas, Focus, NewChatTarget, SearchTarget, VimMode,
};
use crate::compose::Draft;
use crate::images::{ImageStore, MAX_IMAGE_COLS, PhotoKey, visible_image_rect};
use crate::wrap::{
    LineKind, META, WrappedLine, cells, cut, find_matches, graphemes, header_line_with,
    highlight_line, line_cells, one_line, size, thread_footer_line, wrap_message_with,
};

/// The most rows the compose box grows to; a longer draft scrolls inside it.
const COMPOSE_ROWS: usize = 5;
/// Rows of vertical context kept above and below the selected message when stepping with keys.
const SCROLLOFF: usize = 3;
/// Consecutive messages from the same sender within this gap share one visual group.
const GROUP_WINDOW_SECS: i64 = 300;
const FOCUSED: Style = Style::new().fg(Color::Cyan);
const HINT: Style = Style::new().add_modifier(Modifier::DIM);
const UNREAD: Style = Style::new().fg(Color::Cyan);
const SELECTED: Style = Style::new().add_modifier(Modifier::REVERSED);
const SELECTED_ELSEWHERE: Style = Style::new().bg(Color::DarkGray);
const GOOD: Style = Style::new().fg(Color::Green);
const WAITING: Style = Style::new().fg(Color::Yellow);
const BAD: Style = Style::new().fg(Color::Red);
const SEARCH_MATCH: Style = Style::new().bg(Color::Yellow).fg(Color::Black);
const CURRENT_MATCH: Style = Style::new()
    .bg(Color::LightYellow)
    .fg(Color::Black)
    .add_modifier(Modifier::BOLD);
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
    let compose = compose_text(app, right.width.saturating_sub(4));
    let chip_rows = usize::from(app.active_staged_attachment().is_some());
    let compose_height = to_u16(compose.rows.len().clamp(1, COMPOSE_ROWS) + chip_rows + 2);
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
    if app.search.open {
        draw_search(app, frame, frame.area());
    } else if app.new_chat.open {
        draw_new_chat(app, frame, frame.area());
    } else if app.attach_prompt.open {
        draw_attach_prompt(app, frame, frame.area());
    } else if app.thread.open_thread_id.is_some() {
        draw_thread(app, frame, frame.area());
    }
}

fn modal_open(app: &App) -> bool {
    app.search.open
        || app.new_chat.open
        || app.attach_prompt.open
        || app.thread.open_thread_id.is_some()
}

/// The chat list's width: three tenths of the window, at least 24 cells or half a narrow window,
/// at most 40.
fn list_width(width: u16) -> u16 {
    (width / 10 * 3).max(24.min(width / 2)).min(40)
}

fn pane(title: Option<String>, focused: bool) -> Block<'static> {
    let block = Block::bordered()
        .padding(Padding::horizontal(1))
        .border_style(if focused { FOCUSED } else { Style::new() });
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
    let focused = app.focus == Focus::List && !modal_open(app);
    let title = if app.known_only {
        " Chats · known ".to_owned()
    } else {
        " Chats ".to_owned()
    };
    let block = pane(Some(title), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let rows = usize::from(inner.height);
    let visible = app.visible_chats();
    if visible.is_empty() {
        let empty_text = if app.chats.is_empty() {
            if app.known_only && app.contacts_loading {
                "Loading contacts…"
            } else {
                "no chats yet"
            }
        } else if app.known_only && app.contacts_loading {
            "Loading contacts…"
        } else {
            "No known contacts"
        };
        let msg = cut(empty_text, usize::from(inner.width));
        frame.render_widget(Line::styled(msg, HINT), row(inner, 0));
        return;
    }
    // Scrolled no further than the list needs, and far enough to show the cursor.
    let cursor = app.chat_cursor.min(visible.len() - 1);
    let offset = app
        .list_offset
        .min(visible.len().saturating_sub(rows))
        .min(cursor)
        .max((cursor + 1).saturating_sub(rows));
    let now = (app.clock)();
    let mut rendered_rows = Vec::new();
    for (index, chat) in visible.iter().enumerate().skip(offset).take(rows) {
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
        rendered_rows.push((rect, chat.id));
    }
    app.list_offset = offset;
    app.areas.chat_rows = rendered_rows;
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

/// Formats a reply count for thread footers and overlay titles (`"1 reply"` / `"{count} replies"`).
#[must_use]
pub(crate) fn format_reply_count(count: u32) -> String {
    if count == 1 {
        "1 reply".to_owned()
    } else {
        format!("{count} replies")
    }
}

/// Which view is laying out message rows, controlling reply quote deduplication and footers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderContext {
    Timeline,
    Thread,
}

/// One row of the conversation, laid out before it is scrolled.
struct Row {
    line: Line<'static>,
    /// Where the row starts, in cells from the pane's inner left edge, and how wide it is drawn.
    x: u16,
    width: u16,
    /// Horizontal cell span within the pane's inner rect highlighted when the row's message is
    /// selected.
    select_x: u16,
    select_width: u16,
    /// Attachment placeholder hit-box: `(x_in_inner, width, message_id, attachment_index)`.
    opens: Option<(u16, u16, i64, usize)>,
    /// Thread trigger hit-box: `(x_in_inner, width, thread_id, message_index)`.
    thread_trigger: Option<(u16, u16, String, usize)>,
    /// Reserved row belonging to an inline photo (never reversed by `SELECTED`).
    is_image: bool,
}

impl Row {
    fn across(line: Line<'static>, width: u16) -> Row {
        Row {
            line,
            x: 0,
            width,
            select_x: 0,
            select_width: 0,
            opens: None,
            thread_trigger: None,
            is_image: false,
        }
    }

    fn plain(line: Line<'static>, x: u16, width: u16) -> Row {
        Row {
            line,
            x,
            width,
            select_x: 0,
            select_width: 0,
            opens: None,
            thread_trigger: None,
            is_image: false,
        }
    }
}

/// A laid-out inline photo slot and the row range it occupies beneath its caption.
struct PhotoSlot {
    key: PhotoKey,
    rows: Range<usize>,
    x: u16,
    size: Size,
}

/// Horizontal framing cells used by `style` at pane inner `width`, degrading to `0` on narrow
/// panes so message text always keeps room to wrap.
fn frame_chrome(style: MessageStyle, width: u16) -> u16 {
    let max_block = width - width / 5;
    match style {
        MessageStyle::Rail if max_block >= 4 => 2,
        MessageStyle::Box if max_block >= 6 => 4,
        MessageStyle::Rail | MessageStyle::Box => 0,
    }
}

fn draw_conversation(app: &mut App, frame: &mut Frame, area: Rect) {
    let flags = ScrollFlags {
        reveal: std::mem::take(&mut app.reveal_cursor),
        center: std::mem::take(&mut app.center_cursor),
        reveal_older: std::mem::take(&mut app.reveal_loading_older),
        reveal_newer: std::mem::take(&mut app.reveal_loading_newer),
    };
    let focused = app.focus == Focus::Messages && !modal_open(app);
    if app.conversation.is_none() {
        if app.direct.is_some() {
            draw_direct_conversation(app, frame, area, focused, flags);
            return;
        }
        app.scroll_anchor = None;
        frame.render_widget(pane(None, focused), area);
        return;
    }
    let conversation = app.conversation.as_ref().expect("checked above");
    let search_query = app
        .active_message_search
        .as_deref()
        .map_or("", str::trim)
        .to_owned();
    let matches = if search_query.is_empty() {
        Vec::new()
    } else {
        app.message_search_matches()
    };
    let current_match_msg = app
        .message_search_match
        .and_then(|pos| matches.get(pos).copied());
    let title = conversation_title(
        conversation,
        &search_query,
        &matches,
        app.message_search_match,
    );
    let block = pane(Some(title), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        clear_visible_photos(app);
        return;
    }
    let chrome = frame_chrome(app.message_style, inner.width);
    if !modal_open(app)
        && let Some(images) = &mut app.images
    {
        images.ensure_max_cols(MAX_IMAGE_COLS.min(inner.width.saturating_sub(chrome)));
    }
    let conversation = app.conversation.as_ref().expect("checked above");
    let now = (app.clock)();
    let highlight =
        (!search_query.is_empty()).then_some((search_query.as_str(), current_match_msg));
    let (rows, spans, photos) = conversation_rows(
        conversation,
        inner.width,
        now,
        &app.tz,
        app.message_style,
        app.images.as_ref(),
        highlight,
    );
    let height = usize::from(inner.height);
    let total = rows.len();
    let scroll = compute_scroll(app, conversation, &spans, total, height, flags);
    app.scroll_from_bottom = to_u16(scroll);
    let bottom = total - scroll;
    let top = bottom.saturating_sub(height);
    app.scroll_anchor = top_scroll_anchor(conversation, &spans, top, scroll);
    // Bottom-anchored: a conversation shorter than the pane sits on its lower edge.
    let first_y = inner.bottom() - to_u16(bottom - top);
    let selected = app
        .message_cursor
        .filter(|_| focused)
        .and_then(|index| spans.get(index));
    let viewport = Viewport::new(inner, first_y, top, bottom);
    draw_visible_rows(
        &mut app.areas.placeholders,
        Some(&mut app.areas.thread_triggers),
        frame,
        viewport,
        &rows,
        selected,
    );
    if modal_open(app) {
        clear_visible_photos(app);
    } else {
        let images = app.images.as_mut();
        draw_photos(images, &mut app.areas.photos, frame, viewport, &photos);
    }
    push_visible_spans(&spans, viewport, &mut app.areas.message_rows);
    app.areas.newest_on_screen = spans
        .last()
        .is_some_and(|span| span.end > top && span.end <= bottom);
    app.areas.oldest_on_screen = spans
        .first()
        .is_some_and(|span| span.start >= top && span.start < bottom);
}

fn conversation_title(
    conversation: &ConversationView,
    search_query: &str,
    matches: &[usize],
    current_match: Option<usize>,
) -> String {
    let mut title = format!(" {}", one_line(&conversation.title));
    if !search_query.is_empty() {
        let summary = if matches.is_empty() {
            "no matches".to_owned()
        } else {
            match current_match {
                Some(pos) => format!("{}/{}", pos + 1, matches.len()),
                None if matches.len() == 1 => "1 match".to_owned(),
                None => format!("{} matches", matches.len()),
            }
        };
        title.push_str(" · ");
        title.push_str(&summary);
    }
    if conversation.has_newer {
        title.push_str(" · older history (End: latest)");
    }
    title.push(' ');
    title
}

fn draw_direct_conversation(
    app: &mut App,
    frame: &mut Frame,
    area: Rect,
    focused: bool,
    flags: ScrollFlags,
) {
    let direct = app.direct.as_ref().expect("checked above");
    let title = format!(" New chat · {} ", one_line(&direct.to));
    let block = pane(Some(title), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    clear_visible_photos(app);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let direct = app.direct.as_ref().expect("checked above");
    if direct.messages.is_empty() {
        app.scroll_anchor = None;
        app.scroll_from_bottom = 0;
        let hint = cut(
            &format!(
                "Type a message below to start a conversation with {}",
                one_line(&direct.to)
            ),
            usize::from(inner.width),
        );
        frame.render_widget(Line::styled(hint, HINT), row(inner, 0));
        return;
    }
    let now = (app.clock)();
    let (rows, spans, _) = messages_rows(
        &direct.messages,
        false,
        false,
        false,
        inner.width,
        now,
        &app.tz,
        app.message_style,
        None,
        None,
        RenderContext::Timeline,
        None,
    );
    let height = usize::from(inner.height);
    let total = rows.len();
    let max_scroll = total.saturating_sub(height);
    let mut scroll = usize::from(app.scroll_from_bottom).min(max_scroll);
    if let Some(span) = app.message_cursor.and_then(|index| spans.get(index))
        && (flags.center || flags.reveal)
    {
        scroll = revealing(span, total, height, scroll);
    }
    app.scroll_from_bottom = to_u16(scroll);
    app.scroll_anchor = None;
    let bottom = total - scroll;
    let top = bottom.saturating_sub(height);
    let first_y = inner.bottom() - to_u16(bottom - top);
    let selected = app
        .message_cursor
        .filter(|_| focused)
        .and_then(|index| spans.get(index));
    let viewport = Viewport::new(inner, first_y, top, bottom);
    draw_visible_rows(
        &mut app.areas.placeholders,
        Some(&mut app.areas.thread_triggers),
        frame,
        viewport,
        &rows,
        selected,
    );
    push_visible_spans(&spans, viewport, &mut app.areas.message_rows);
}

#[derive(Clone, Copy)]
struct Viewport {
    inner: Rect,
    first_y: u16,
    top: usize,
    bottom: usize,
}

impl Viewport {
    const fn new(inner: Rect, first_y: u16, top: usize, bottom: usize) -> Self {
        Self {
            inner,
            first_y,
            top,
            bottom,
        }
    }
}

fn push_visible_spans(spans: &[Range<usize>], vp: Viewport, out: &mut Vec<(Rect, usize)>) {
    for (index, span) in spans.iter().enumerate() {
        let (from, to) = (span.start.max(vp.top), span.end.min(vp.bottom));
        if from < to {
            let y = vp.first_y + to_u16(from - vp.top);
            out.push((
                Rect::new(vp.inner.x, y, vp.inner.width, to_u16(to - from)),
                index,
            ));
        }
    }
}

fn clear_visible_photos(app: &mut App) {
    if let Some(images) = &mut app.images {
        images.set_visible(std::iter::empty());
    }
}

fn draw_visible_rows(
    placeholders_out: &mut Vec<(Rect, i64, usize)>,
    mut triggers_out: Option<&mut Vec<(Rect, String, usize)>>,
    frame: &mut Frame,
    vp: Viewport,
    rows: &[Row],
    selected: Option<&Range<usize>>,
) {
    let height = vp.bottom.saturating_sub(vp.top);
    for (offset, (index, row)) in rows
        .iter()
        .enumerate()
        .skip(vp.top)
        .take(height)
        .enumerate()
    {
        let y = vp.first_y + to_u16(offset);
        let rect = Rect::new(
            vp.inner.x + row.x,
            y,
            row.width.min(vp.inner.width.saturating_sub(row.x)),
            1,
        );
        frame.render_widget(&row.line, rect);
        if !row.is_image
            && row.select_width > 0
            && selected.is_some_and(|span| span.contains(&index))
        {
            let sel = Rect::new(
                vp.inner.x + row.select_x,
                y,
                row.select_width
                    .min(vp.inner.width.saturating_sub(row.select_x)),
                1,
            );
            frame.buffer_mut().set_style(sel, SELECTED);
        }
        if let Some((ox, ow, message_id, attachment)) = row.opens {
            let hit = Rect::new(
                vp.inner.x + ox,
                y,
                ow.min(vp.inner.width.saturating_sub(ox)),
                1,
            );
            if hit.width > 0 {
                placeholders_out.push((hit, message_id, attachment));
            }
        }
        if let Some(triggers) = triggers_out.as_deref_mut()
            && let Some((tx, tw, thread_id, msg_index)) = &row.thread_trigger
        {
            let hit = Rect::new(
                vp.inner.x + *tx,
                y,
                (*tw).min(vp.inner.width.saturating_sub(*tx)),
                1,
            );
            if hit.width > 0 {
                triggers.push((hit, thread_id.clone(), *msg_index));
            }
        }
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "one-shot scroll overrides consumed on each draw"
)]
#[derive(Clone, Copy)]
struct ScrollFlags {
    reveal: bool,
    center: bool,
    reveal_older: bool,
    reveal_newer: bool,
}

fn compute_scroll(
    app: &App,
    conversation: &ConversationView,
    spans: &[Range<usize>],
    total: usize,
    height: usize,
    flags: ScrollFlags,
) -> usize {
    let max_scroll = total.saturating_sub(height);
    // Preserve the anchored top message's screen row whenever an anchor is active (scrolled up
    // or viewing detached history); when no anchor is set (`scroll == 0` at the live tail), follow
    // new messages at the bottom.
    let mut scroll = if let Some((key, delta)) = app.scroll_anchor
        && let Some(index) = conversation.messages.iter().position(|m| m.key == key)
        && let Some(span) = spans.get(index)
    {
        let start = isize::try_from(span.start).unwrap_or(isize::MAX);
        let anchored_top = usize::try_from(start.saturating_add(delta)).unwrap_or(0);
        total.saturating_sub(anchored_top.saturating_add(height))
    } else {
        usize::from(app.scroll_from_bottom)
    }
    .min(max_scroll);
    if let Some(span) = app.message_cursor.and_then(|index| spans.get(index))
        && (flags.center || flags.reveal)
    {
        if flags.center {
            let target_top = span
                .start
                .saturating_sub(height.saturating_sub(span.len()) / 2)
                .min(max_scroll);
            scroll = total.saturating_sub(target_top.saturating_add(height));
        } else {
            scroll = revealing(span, total, height, scroll);
            // At boundary messages, keep a newly shown loading banner in view when cursor reveal
            // fires in the same batch; Box framing pushes message 0 past scrolloff.
            if flags.reveal_older && conversation.loading_older && app.message_cursor == Some(0) {
                scroll = max_scroll;
            } else if flags.reveal_newer
                && conversation.loading_newer
                && app.message_cursor == conversation.messages.len().checked_sub(1)
            {
                scroll = 0;
            }
        }
    } else if flags.reveal_older && conversation.loading_older {
        scroll = max_scroll;
    } else if flags.reveal_newer && conversation.loading_newer {
        scroll = 0;
    }
    scroll
}

fn top_scroll_anchor(
    conversation: &ConversationView,
    spans: &[Range<usize>],
    top: usize,
    scroll: usize,
) -> Option<(MessageKey, isize)> {
    // Detached history keeps an anchor even at scroll == 0 so LoadNewer appends below without
    // jumping away from the slice's bottom.
    if scroll == 0 && !conversation.has_newer {
        return None;
    }
    let (index, span) = spans.iter().enumerate().find(|(_, span)| span.end > top)?;
    let key = conversation.messages.get(index)?.key;
    let top = isize::try_from(top).ok()?;
    let start = isize::try_from(span.start).ok()?;
    Some((key, top - start))
}

fn draw_photos(
    images: Option<&mut ImageStore>,
    photos_out: &mut Vec<(Rect, i64, usize)>,
    frame: &mut Frame,
    vp: Viewport,
    photos: &[PhotoSlot],
) {
    let Some(images) = images else {
        return;
    };
    let buf_area = *frame.buffer_mut().area();
    let Ok(top_offset) = isize::try_from(vp.first_y.saturating_sub(vp.inner.y)) else {
        return;
    };
    let mut visible = Vec::new();
    for slot in photos {
        if slot.rows.end <= vp.top || slot.rows.start >= vp.bottom {
            continue;
        }
        let Some(rel_y) = isize::try_from(slot.rows.start)
            .ok()
            .zip(isize::try_from(vp.top).ok())
            .and_then(|(start, top)| i16::try_from(top_offset + (start - top)).ok())
        else {
            continue;
        };
        let Ok(x) = i16::try_from(slot.x) else {
            continue;
        };
        if let Some(rect) = visible_image_rect(vp.inner, (x, rel_y), slot.size, buf_area) {
            visible.push(slot.key);
            images.render(slot.key, vp.inner, (x, rel_y), frame.buffer_mut());
            photos_out.push((rect, slot.key.0, slot.key.1));
        }
    }
    images.set_visible(visible);
}

/// The scroll that puts `span` on screen with up to `SCROLLOFF` rows of vertical context above
/// and below when the viewport allows, or its first rows when taller than the pane, moving the
/// view no further than needed and never oscillating.
fn revealing(span: &Range<usize>, total: usize, height: usize, scroll: usize) -> usize {
    let max_scroll = total.saturating_sub(height);
    if max_scroll == 0 {
        return 0;
    }
    let scroll = scroll.min(max_scroll);
    if span.len() >= height {
        return total
            .saturating_sub(span.start.saturating_add(height))
            .min(max_scroll);
    }
    // Cap the margin to half the remaining viewport slack so keeping one edge in view can never
    // push the opposite edge out of bounds.
    let margin = SCROLLOFF.min((height - span.len()) / 2);
    let bottom = total - scroll;
    let top = bottom - height;
    let want_top = span.start.saturating_sub(margin);
    let want_bottom = span.end.saturating_add(margin).min(total);
    if top > want_top {
        total.saturating_sub(want_top.saturating_add(height))
    } else if bottom < want_bottom {
        total.saturating_sub(want_bottom)
    } else {
        scroll
    }
}

/// Whether `next` joins `prev`'s visual sender group: same side, matching sender, same reply
/// thread state, same local calendar day, and within five minutes (splitting after thread roots).
fn same_group(prev: &MessageView, next: &MessageView, tz: &TimeZone, is_group: bool) -> bool {
    if prev.from_me != next.from_me {
        return false;
    }
    if prev.reply.is_some() != next.reply.is_some() {
        return false;
    }
    if prev.reply.is_some() && prev.thread_id != next.thread_id {
        return false;
    }
    if prev.reply.is_none() && prev.thread_reply_count > 0 {
        return false;
    }
    if !next.from_me {
        if is_group && prev.sender.is_none() {
            return false;
        }
        if prev.sender != next.sender {
            return false;
        }
    }
    if tz.to_datetime(prev.at).date() != tz.to_datetime(next.at).date() {
        return false;
    }
    let gap = next.at.duration_since(prev.at);
    gap >= SignedDuration::ZERO && gap <= SignedDuration::from_secs(GROUP_WINDOW_SECS)
}

/// Whether `kind` belongs inside a message's accent rail (as against trailing metadata below it).
fn is_framed(kind: LineKind) -> bool {
    matches!(
        kind,
        LineKind::Reply | LineKind::Attachment(_) | LineKind::Body
    )
}

struct PreparedMessage {
    message_id: Option<i64>,
    msg_index: usize,
    thread_id: Option<String>,
    from_me: bool,
    lines: Vec<WrappedLine>,
    photo_sizes: Vec<Option<Size>>,
}

fn prepare_group_messages(
    group: &[MessageView],
    start_index: usize,
    wrap_width: u16,
    images: Option<&ImageStore>,
    highlight: Option<(&str, Option<usize>)>,
    clock: (Timestamp, &TimeZone),
    context: RenderContext,
) -> Vec<PreparedMessage> {
    group
        .iter()
        .enumerate()
        .map(|(offset, message)| {
            let msg_index = start_index + offset;
            let show_reply = context == RenderContext::Timeline && offset == 0;
            let message_id = match message.key {
                MessageKey::Row(id) => Some(id),
                MessageKey::Local(_) => None,
            };
            let msg_highlight = highlight.map(|(needle, current)| {
                let style = if current == Some(msg_index) {
                    CURRENT_MATCH
                } else {
                    SEARCH_MATCH
                };
                (needle, style)
            });
            let mut lines = if let Some(store) = images {
                wrap_message_with(
                    message,
                    wrap_width,
                    true,
                    |idx| message_id.is_some_and(|id| store.failed((id, idx))),
                    msg_highlight,
                    clock,
                    show_reply,
                )
                .lines
            } else {
                wrap_message_with(
                    message,
                    wrap_width,
                    false,
                    |_| false,
                    msg_highlight,
                    clock,
                    show_reply,
                )
                .lines
            };
            // A message always has a row, so a cursor on it has somewhere to be.
            if lines.is_empty() {
                lines.push(WrappedLine {
                    line: Line::default(),
                    kind: LineKind::Body,
                });
            }
            let photo_sizes = if message.body == Body::Unsent {
                Vec::new()
            } else {
                message
                    .attachments
                    .iter()
                    .enumerate()
                    .map(|(index, att)| {
                        let id = message_id?;
                        if att.kind != AttachmentKind::Photo {
                            return None;
                        }
                        let size = images?.reserved_size((id, index))?;
                        (size.width > 0 && size.height > 0).then_some(size)
                    })
                    .collect()
            };
            PreparedMessage {
                message_id,
                msg_index,
                thread_id: message.thread_id.clone(),
                from_me: message.from_me,
                lines,
                photo_sizes,
            }
        })
        .collect()
}

fn timeline_group_footer(
    messages: &[MessageView],
    start: usize,
    end: usize,
) -> Option<(String, u32, usize)> {
    let last_idx = end - 1;
    let last = &messages[last_idx];
    let tid = last.thread_id.as_ref()?;
    if last.thread_reply_count == 0 {
        return None;
    }
    if last.reply.is_none() {
        return Some((tid.clone(), last.thread_reply_count, last_idx));
    }
    let direct_after_root = start.checked_sub(1).is_some_and(|prev_idx| {
        let prev = &messages[prev_idx];
        prev.reply.is_none() && prev.thread_id == last.thread_id
    });
    if last.thread_reply_count >= 2 || !direct_after_root {
        Some((tid.clone(), last.thread_reply_count, last_idx))
    } else {
        None
    }
}

fn reply_trigger(
    kind: LineKind,
    thread_id: Option<&str>,
    x: usize,
    width: usize,
    msg_index: usize,
) -> Option<(u16, u16, String, usize)> {
    match (kind, thread_id) {
        (LineKind::Reply, Some(tid)) => Some((to_u16(x), to_u16(width), tid.to_owned(), msg_index)),
        _ => None,
    }
}

fn push_thread_footer_row(
    rows: &mut Vec<Row>,
    from_me: bool,
    width: u16,
    max_block: u16,
    (tid, count, anchor_msg_index): (String, u32, usize),
) {
    let footer = thread_footer_line(count, usize::from(max_block.max(1)));
    let footer_width = line_cells(&footer).min(usize::from(width));
    let footer_x = if from_me {
        usize::from(width).saturating_sub(footer_width)
    } else {
        0
    };
    let fx = to_u16(footer_x);
    let fw = to_u16(footer_width);
    rows.push(Row {
        line: footer,
        x: fx,
        width: fw,
        select_x: 0,
        select_width: 0,
        opens: None,
        thread_trigger: Some((fx, fw, tid, anchor_msg_index)),
        is_image: false,
    });
}

/// The conversation's rows at `width` cells, oldest first, and the rows each message and inline
/// photo take.
fn conversation_rows(
    conversation: &ConversationView,
    width: u16,
    now: Timestamp,
    tz: &TimeZone,
    style: MessageStyle,
    images: Option<&ImageStore>,
    highlight: Option<(&str, Option<usize>)>,
) -> (Vec<Row>, Vec<Range<usize>>, Vec<PhotoSlot>) {
    messages_rows(
        &conversation.messages,
        conversation.is_group,
        conversation.loading_older,
        conversation.loading_newer,
        width,
        now,
        tz,
        style,
        images,
        highlight,
        RenderContext::Timeline,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn messages_rows(
    messages: &[MessageView],
    is_group: bool,
    loading_older: bool,
    loading_newer: bool,
    width: u16,
    now: Timestamp,
    tz: &TimeZone,
    style: MessageStyle,
    images: Option<&ImageStore>,
    highlight: Option<(&str, Option<usize>)>,
    context: RenderContext,
    initial_last_day: Option<Date>,
) -> (Vec<Row>, Vec<Range<usize>>, Vec<PhotoSlot>) {
    let mut rows = Vec::new();
    let mut spans = Vec::with_capacity(messages.len());
    let mut photos = Vec::new();
    if loading_older {
        let loading = cut("loading older messages…", usize::from(width));
        rows.push(Row::across(Line::styled(loading, HINT).centered(), width));
    }
    // A fifth of the pane is left over, so that the user's messages, on the right, and others',
    // on the left, read apart.
    let max_block = width - width / 5;
    let chrome = frame_chrome(style, width);
    let wrap_width = max_block.saturating_sub(chrome).max(1);
    let today = tz.to_datetime(now).date();
    let mut last_day = initial_last_day;
    let mut start = 0;
    while start < messages.len() {
        let mut end = start + 1;
        while end < messages.len() && same_group(&messages[end - 1], &messages[end], tz, is_group) {
            end += 1;
        }
        let group = &messages[start..end];
        if start > 0 {
            rows.push(Row::across(Line::default(), width));
        }
        let day = tz.to_datetime(group[0].at).date();
        if last_day != Some(day) {
            rows.push(Row::across(separator(day, today, width), width));
            last_day = Some(day);
        }
        let time = tz.to_datetime(group[0].at).strftime("%H:%M").to_string();
        let header_highlight = if is_group
            && !group[0].from_me
            && group[0].sender.is_some()
            && group.iter().any(|msg| matches!(msg.body, Body::Text(_)))
        {
            highlight.map(|(needle, current)| {
                let style = if current.is_some_and(|idx| (start..end).contains(&idx)) {
                    CURRENT_MATCH
                } else {
                    SEARCH_MATCH
                };
                (needle, style)
            })
        } else {
            None
        };
        let header = header_line_with(&group[0], max_block, is_group, &time, header_highlight);
        let header_width = line_cells(&header).min(usize::from(width));
        let header_x = if group[0].from_me {
            usize::from(width).saturating_sub(header_width)
        } else {
            0
        };
        rows.push(Row::plain(header, to_u16(header_x), to_u16(header_width)));
        let prepared = prepare_group_messages(
            group,
            start,
            wrap_width,
            images,
            highlight,
            (now, tz),
            context,
        );
        match (style, chrome) {
            (MessageStyle::Rail, 2) => {
                push_rail_group(prepared, width, &mut rows, &mut spans, &mut photos);
            }
            (MessageStyle::Box, 4) => {
                push_boxed_group(
                    prepared,
                    group[0].from_me,
                    width,
                    &mut rows,
                    &mut spans,
                    &mut photos,
                );
            }
            _ => push_unframed_group(prepared, width, &mut rows, &mut spans, &mut photos),
        }
        if context == RenderContext::Timeline
            && let Some(footer_spec) = timeline_group_footer(messages, start, end)
        {
            push_thread_footer_row(&mut rows, group[0].from_me, width, max_block, footer_spec);
        }
        start = end;
    }
    if loading_newer {
        let loading = cut("loading newer messages…", usize::from(width));
        rows.push(Row::across(Line::styled(loading, HINT).centered(), width));
    }
    (rows, spans, photos)
}

fn frame_rail_line(line: Line<'static>, from_me: bool, content_width: usize) -> Line<'static> {
    if from_me {
        let pad = content_width.saturating_sub(line_cells(&line));
        let mut spans_vec = line.spans;
        if pad > 0 {
            spans_vec.push(Span::raw(" ".repeat(pad)));
        }
        spans_vec.push(Span::styled(" ▕", META));
        Line::from(spans_vec)
    } else {
        let mut spans_vec = Vec::with_capacity(line.spans.len() + 1);
        spans_vec.push(Span::styled("▎ ", META));
        spans_vec.extend(line.spans);
        Line::from(spans_vec)
    }
}

fn push_photo_slot(
    key: PhotoKey,
    photo_x: usize,
    size: Size,
    rows: &mut Vec<Row>,
    photos: &mut Vec<PhotoSlot>,
    make_row: impl Fn() -> Row,
) {
    let img_start = rows.len();
    for _ in 0..size.height {
        rows.push(make_row());
    }
    photos.push(PhotoSlot {
        key,
        rows: img_start..rows.len(),
        x: to_u16(photo_x),
        size,
    });
}

fn push_rail_group(
    group: Vec<PreparedMessage>,
    width: u16,
    rows: &mut Vec<Row>,
    spans: &mut Vec<Range<usize>>,
    photos: &mut Vec<PhotoSlot>,
) {
    let inner_limit = usize::from(width.saturating_sub(2));
    for msg in group {
        let start = rows.len();
        let text_max = msg
            .lines
            .iter()
            .filter(|item| is_framed(item.kind))
            .map(|item| line_cells(&item.line))
            .max()
            .unwrap_or(0);
        let image_max = msg
            .photo_sizes
            .iter()
            .flatten()
            .map(|size| usize::from(size.width))
            .max()
            .unwrap_or(0);
        let content_width = text_max.max(image_max).max(1).min(inner_limit);
        let block_width = content_width + 2;
        let block_x = if msg.from_me {
            usize::from(width).saturating_sub(block_width)
        } else {
            0
        };
        let content_x = if msg.from_me { block_x } else { 2 };
        for WrappedLine { line, kind } in msg.lines {
            if is_framed(kind) {
                let orig_cells = line_cells(&line);
                let framed = frame_rail_line(line, msg.from_me, content_width);
                let opens = match (kind, msg.message_id) {
                    (LineKind::Attachment(idx), Some(id)) => {
                        Some((to_u16(content_x), to_u16(orig_cells), id, idx))
                    }
                    _ => None,
                };
                let thread_trigger = reply_trigger(
                    kind,
                    msg.thread_id.as_deref(),
                    content_x,
                    orig_cells,
                    msg.msg_index,
                );
                rows.push(Row {
                    line: framed,
                    x: to_u16(block_x),
                    width: to_u16(block_width),
                    select_x: to_u16(content_x),
                    select_width: to_u16(content_width),
                    opens,
                    thread_trigger,
                    is_image: false,
                });
                if let Some((_, _, id, idx)) = opens
                    && let Some(size) = msg.photo_sizes.get(idx).copied().flatten()
                {
                    let (rail_text, rail_x) = if msg.from_me {
                        (" ▕", block_x + content_width)
                    } else {
                        ("▎ ", 0)
                    };
                    push_photo_slot((id, idx), content_x, size, rows, photos, || Row {
                        line: Line::styled(rail_text, META),
                        x: to_u16(rail_x),
                        width: 2,
                        select_x: 0,
                        select_width: 0,
                        opens: None,
                        thread_trigger: None,
                        is_image: true,
                    });
                }
            } else {
                let wide = line_cells(&line).min(usize::from(width));
                let x = if msg.from_me {
                    usize::from(width).saturating_sub(wide + 2)
                } else {
                    2.min(usize::from(width).saturating_sub(wide))
                };
                rows.push(Row {
                    line,
                    x: to_u16(x),
                    width: to_u16(wide),
                    select_x: to_u16(x),
                    select_width: to_u16(wide),
                    opens: None,
                    thread_trigger: None,
                    is_image: false,
                });
            }
        }
        spans.push(start..rows.len());
    }
}

fn push_boxed_group(
    group: Vec<PreparedMessage>,
    from_me: bool,
    width: u16,
    rows: &mut Vec<Row>,
    spans: &mut Vec<Range<usize>>,
    photos: &mut Vec<PhotoSlot>,
) {
    let inner_limit = usize::from(width.saturating_sub(4));
    let text_max = group
        .iter()
        .flat_map(|msg| msg.lines.iter())
        .map(|item| line_cells(&item.line))
        .max()
        .unwrap_or(0);
    let image_max = group
        .iter()
        .flat_map(|msg| msg.photo_sizes.iter().flatten())
        .map(|size| usize::from(size.width))
        .max()
        .unwrap_or(0);
    let content_width = text_max.max(image_max).max(1).min(inner_limit);
    let box_width = content_width + 4;
    let box_x = if from_me {
        usize::from(width).saturating_sub(box_width)
    } else {
        0
    };
    let content_x = box_x + 2;
    let rule = "─".repeat(content_width + 2);
    rows.push(Row::plain(
        Line::styled(format!("╭{rule}╮"), META),
        to_u16(box_x),
        to_u16(box_width),
    ));
    for msg in group {
        let start = rows.len();
        for WrappedLine { line, kind } in msg.lines {
            let orig_cells = line_cells(&line);
            let pad = content_width.saturating_sub(orig_cells);
            let mut spans_vec = Vec::with_capacity(line.spans.len() + 3);
            spans_vec.push(Span::styled("│ ", META));
            if msg.from_me && !is_framed(kind) {
                if pad > 0 {
                    spans_vec.push(Span::raw(" ".repeat(pad)));
                }
                spans_vec.extend(line.spans);
            } else {
                spans_vec.extend(line.spans);
                if pad > 0 {
                    spans_vec.push(Span::raw(" ".repeat(pad)));
                }
            }
            spans_vec.push(Span::styled(" │", META));
            let opens = match (kind, msg.message_id) {
                (LineKind::Attachment(idx), Some(id)) => {
                    Some((to_u16(content_x), to_u16(orig_cells), id, idx))
                }
                _ => None,
            };
            let thread_trigger = reply_trigger(
                kind,
                msg.thread_id.as_deref(),
                content_x,
                orig_cells,
                msg.msg_index,
            );
            rows.push(Row {
                line: Line::from(spans_vec),
                x: to_u16(box_x),
                width: to_u16(box_width),
                select_x: to_u16(box_x + 1),
                select_width: to_u16(content_width + 2),
                opens,
                thread_trigger,
                is_image: false,
            });
            if let Some((_, _, id, idx)) = opens
                && let Some(size) = msg.photo_sizes.get(idx).copied().flatten()
            {
                push_photo_slot((id, idx), content_x, size, rows, photos, || Row {
                    line: Line::from(vec![
                        Span::styled("│ ", META),
                        Span::raw(" ".repeat(content_width)),
                        Span::styled(" │", META),
                    ]),
                    x: to_u16(box_x),
                    width: to_u16(box_width),
                    select_x: 0,
                    select_width: 0,
                    opens: None,
                    thread_trigger: None,
                    is_image: true,
                });
            }
        }
        spans.push(start..rows.len());
    }
    rows.push(Row::plain(
        Line::styled(format!("╰{rule}╯"), META),
        to_u16(box_x),
        to_u16(box_width),
    ));
}

fn push_unframed_group(
    group: Vec<PreparedMessage>,
    width: u16,
    rows: &mut Vec<Row>,
    spans: &mut Vec<Range<usize>>,
    photos: &mut Vec<PhotoSlot>,
) {
    let limit = usize::from(width);
    for msg in group {
        let start = rows.len();
        let text_max = msg
            .lines
            .iter()
            .filter(|item| is_framed(item.kind))
            .map(|item| line_cells(&item.line))
            .max()
            .unwrap_or(0);
        let image_max = msg
            .photo_sizes
            .iter()
            .flatten()
            .map(|size| usize::from(size.width))
            .max()
            .unwrap_or(0);
        let block = text_max.max(image_max).max(1).min(limit);
        let block_x = if msg.from_me {
            limit.saturating_sub(block)
        } else {
            0
        };
        for WrappedLine { line, kind } in msg.lines {
            let wide = line_cells(&line).min(limit);
            let (x, row_width) = if msg.from_me && !is_framed(kind) {
                (limit.saturating_sub(wide), wide)
            } else {
                (block_x, block)
            };
            let opens = match (kind, msg.message_id) {
                (LineKind::Attachment(idx), Some(id)) => Some((to_u16(x), to_u16(wide), id, idx)),
                _ => None,
            };
            let thread_trigger =
                reply_trigger(kind, msg.thread_id.as_deref(), x, wide, msg.msg_index);
            rows.push(Row {
                line,
                x: to_u16(x),
                width: to_u16(row_width),
                select_x: to_u16(x),
                select_width: to_u16(row_width),
                opens,
                thread_trigger,
                is_image: false,
            });
            if let Some((_, _, id, idx)) = opens
                && let Some(size) = msg.photo_sizes.get(idx).copied().flatten()
            {
                push_photo_slot((id, idx), block_x, size, rows, photos, || Row {
                    line: Line::default(),
                    x: to_u16(block_x),
                    width: to_u16(block),
                    select_x: 0,
                    select_width: 0,
                    opens: None,
                    thread_trigger: None,
                    is_image: true,
                });
            }
        }
        spans.push(start..rows.len());
    }
}

fn separator(day: Date, today: Date, width: u16) -> Line<'static> {
    let label = if day == today {
        "Today".to_owned()
    } else if day == today.saturating_sub(1.days()) {
        "Yesterday".to_owned()
    } else {
        day.strftime("%a, %b %-d, %Y").to_string()
    };
    let room = usize::from(width);
    let padded = format!(" {label} ");
    let padded_cells = cells(&padded);
    let text = if padded_cells + 2 <= room {
        let dashes = room - padded_cells;
        let left = dashes / 2;
        let right = dashes - left;
        format!("{}{padded}{}", "─".repeat(left), "─".repeat(right))
    } else {
        cut(&label, room)
    };
    Line::styled(text, HINT).centered()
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
    let (can_send, draft) = if let Some(conversation) = &app.conversation {
        (conversation.can_send, app.drafts.get(&conversation.chat_id))
    } else if let Some(direct) = &app.direct {
        (direct.can_send, app.direct_drafts.get(&direct.to))
    } else {
        return Compose::hint(if app.mouse {
            "Enter or a click on a chat opens it"
        } else {
            "Enter on a chat opens it"
        });
    };
    if !can_send {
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
    let (text, cursor) = draft.map_or(("", 0), |draft| (draft.text(), draft.cursor()));
    if text.is_empty() {
        return Compose {
            cursor: Some((0, 0)),
            ..Compose::hint("Enter sends · Shift/Alt-Enter or Ctrl-J: new line")
        };
    }
    let (rows, cursor) = lay_out_draft(text, cursor, usize::from(width));
    Compose {
        rows: rows.into_iter().map(Line::from).collect(),
        cursor: Some(cursor),
    }
}

/// A draft in rows of at most `width` cells, broken at its line breaks and between graphemes, and
/// the row and column of the cursor at byte `cursor`. Control characters other than `\n` render as
/// spaces so pasted tabs and control bytes stay visible and keep the cursor aligned.
fn lay_out_draft(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, u16)) {
    let width = width.max(1);
    let mut cleaned = String::with_capacity(text.len());
    let mut mapped_cursor = 0;
    for (idx, ch) in text.char_indices() {
        if idx == cursor {
            mapped_cursor = cleaned.len();
        }
        cleaned.push(if ch.is_control() && ch != '\n' {
            ' '
        } else {
            ch
        });
    }
    if cursor >= text.len() {
        mapped_cursor = cleaned.len();
    }
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut column = 0;
    let mut at = None;
    let mut offset = 0;
    for (number, line) in cleaned.split('\n').enumerate() {
        if number > 0 {
            rows.push(std::mem::take(&mut current));
            column = 0;
        }
        for (start, grapheme, wide) in graphemes(line) {
            if column > 0 && column + wide > width {
                rows.push(std::mem::take(&mut current));
                column = 0;
            }
            if at.is_none() && mapped_cursor <= offset + start {
                at = Some((rows.len(), column));
            }
            current.push_str(grapheme);
            column += wide;
        }
        if at.is_none() && mapped_cursor <= offset + line.len() {
            at = Some((rows.len(), column));
        }
        offset += line.len() + 1;
    }
    rows.push(current);
    let (row, column) = at.unwrap_or((rows.len() - 1, column));
    (rows, (row, to_u16(column)))
}

fn compose_title(app: &App, focused: bool) -> Option<String> {
    if !app.vim || !focused {
        return None;
    }
    Some(match app.vim_mode {
        VimMode::Insert => " INSERT ".to_owned(),
        VimMode::Normal => match app.pending_key {
            Some(key) => format!(" NORMAL ({}) ", key.as_char()),
            None => " NORMAL ".to_owned(),
        },
    })
}

fn draw_compose(app: &App, frame: &mut Frame, area: Rect, compose: Compose) {
    let focused = app.focus == Focus::Compose && !modal_open(app);
    let mut block = pane(None, focused);
    if let Some(title) = compose_title(app, focused) {
        block = block.title_bottom(title);
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let text_inner = if let Some(staged) = app.active_staged_attachment() {
        let kind = match staged.kind {
            AttachmentKind::Photo => "photo",
            AttachmentKind::File | AttachmentKind::Missing => "file",
        };
        let chip = format!(
            "[{kind} {} · {}] · Ctrl-X remove",
            one_line(&staged.name),
            size(staged.bytes),
        );
        let chip_style = Style::new().fg(Color::Cyan).add_modifier(Modifier::DIM);
        frame.render_widget(
            Line::styled(cut(&chip, usize::from(inner.width)), chip_style),
            row(inner, 0),
        );
        Rect {
            y: inner.y + 1,
            height: inner.height.saturating_sub(1),
            ..inner
        }
    } else {
        inner
    };
    let height = usize::from(text_inner.height);
    if height == 0 {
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
        frame.render_widget(line, row(text_inner, offset));
    }
    if focused && let Some((cursor_row, column)) = compose.cursor {
        // A cursor after a full row's last cell would land on the border: it stays on that cell.
        let x = text_inner.x + column.min(text_inner.width - 1);
        let y = text_inner.y + to_u16(cursor_row - first);
        frame.set_cursor_position(Position::new(x, y));
    }
}

/// Centered rect for the Attach file modal, sized to fit its input, optional error, and up to 8
/// Tab-completion candidates while clamping safely on tiny screens.
fn attach_overlay_area(screen: Rect, candidate_rows: usize, has_error: bool) -> Rect {
    let width = (screen.width.saturating_mul(3) / 4)
        .clamp(40, 76)
        .min(screen.width);
    let extra_candidates = if candidate_rows > 0 {
        1 + candidate_rows
    } else {
        0
    };
    let desired_inner = 1 + usize::from(has_error) + extra_candidates;
    let height = to_u16(desired_inner.max(3) + 2).min(screen.height);
    let x = screen.x + screen.width.saturating_sub(width) / 2;
    let y = screen.y + screen.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

fn draw_attach_prompt(app: &mut App, frame: &mut Frame, area: Rect) {
    let candidate_rows = app.attach_prompt.candidates.len().min(8);
    let has_error = app.attach_prompt.error.is_some();
    let popup = attach_overlay_area(area, candidate_rows, has_error);
    app.areas.attach_overlay = Some(popup);
    if popup.width == 0 || popup.height == 0 {
        return;
    }
    frame.render_widget(Clear, popup);
    let title = if popup.width >= 73 {
        " Attach file (Tab: complete · Ctrl-V/Alt-V: clipboard · Enter: attach) "
    } else {
        " Attach file "
    };
    let block = pane(Some(title.to_owned()), true);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if let Some(pos) = draw_search_input(
        frame,
        row(inner, 0),
        "Path: ",
        &app.attach_prompt.input,
        "~/path/to/file or drop file here",
    ) {
        frame.set_cursor_position(pos);
    }
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    let mut next_row = 1usize;
    if let Some(err) = &app.attach_prompt.error
        && next_row < height
    {
        frame.render_widget(
            Line::styled(cut(&one_line(err), width), BAD),
            row(inner, next_row),
        );
        next_row += 1;
    }
    if !app.attach_prompt.candidates.is_empty() && next_row < height {
        if height - next_row > 1 {
            frame.render_widget(Line::styled("─".repeat(width), HINT), row(inner, next_row));
            next_row += 1;
        }
        for candidate in app.attach_prompt.candidates.iter().take(8) {
            if next_row >= height {
                break;
            }
            frame.render_widget(
                Line::styled(cut(&format!("  {}", one_line(candidate)), width), HINT),
                row(inner, next_row),
            );
            next_row += 1;
        }
    } else if !has_error && next_row + 1 < height {
        frame.render_widget(
            Line::styled(
                cut(
                    "Tab: complete · Ctrl-V/Alt-V: paste image · Esc: cancel",
                    width,
                ),
                HINT,
            ),
            row(inner, next_row + 1),
        );
    }
}

/// Centered rect for the unified Search overlay, clamped so it fits even in tiny screens.
fn search_overlay_area(screen: Rect) -> Rect {
    let width = (screen.width.saturating_mul(3) / 4)
        .clamp(36, 76)
        .min(screen.width);
    let height = (screen.height.saturating_mul(3) / 4)
        .clamp(10, 24)
        .min(screen.height);
    let x = screen.x + screen.width.saturating_sub(width) / 2;
    let y = screen.y + screen.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

/// Draws a single-line search input (`prefix` + `draft`, or dimmed `placeholder` when empty),
/// horizontally scrolled to keep the cursor visible. Returns the cursor position.
fn draw_search_input(
    frame: &mut Frame,
    area: Rect,
    prefix: &str,
    draft: &Draft,
    placeholder: &str,
) -> Option<Position> {
    let total_width = usize::from(area.width);
    if total_width == 0 || area.height == 0 {
        return None;
    }
    let prefix_cells = cells(prefix);
    let input_width = total_width.saturating_sub(prefix_cells);
    if input_width == 0 {
        let shown = cut(&format!("{prefix}{}", one_line(draft.text())), total_width);
        frame.render_widget(Line::styled(shown, FOCUSED), area);
        return Some(Position::new(area.x + area.width - 1, area.y));
    }
    if draft.text().is_empty() {
        let hint = cut(placeholder, input_width);
        frame.render_widget(
            Line::from(vec![
                Span::styled(prefix.to_owned(), FOCUSED),
                Span::styled(hint, HINT),
            ]),
            area,
        );
        let rel_x = prefix_cells.min(total_width - 1);
        return Some(Position::new(area.x + to_u16(rel_x), area.y));
    }
    // Map control characters (including multi-byte C1 controls) to spaces while remapping
    // `draft.cursor()` so grapheme offsets stay in sync with the cursor position.
    let mut text = String::with_capacity(draft.text().len());
    let mut cursor_byte = 0;
    for (idx, ch) in draft.text().char_indices() {
        if idx == draft.cursor() {
            cursor_byte = text.len();
        }
        text.push(if ch.is_control() { ' ' } else { ch });
    }
    if draft.cursor() >= draft.text().len() {
        cursor_byte = text.len();
    }
    let gs = graphemes(&text);
    let cursor_col: usize = gs
        .iter()
        .take_while(|(start, _, _)| *start < cursor_byte)
        .map(|(_, _, wide)| *wide)
        .sum();
    let cursor_room = gs
        .iter()
        .find(|(start, _, _)| *start >= cursor_byte)
        .map_or(1, |(_, _, wide)| (*wide).max(1))
        .min(input_width);
    let min_scroll = (cursor_col + cursor_room).saturating_sub(input_width);
    let mut visible = String::new();
    let mut col = 0;
    let mut shown_cols = 0;
    let mut actual_scroll = None;
    for (_, grapheme, wide) in gs {
        if col >= min_scroll {
            if shown_cols + wide > input_width {
                break;
            }
            actual_scroll.get_or_insert(col);
            visible.push_str(grapheme);
            shown_cols += wide;
        }
        col += wide;
    }
    let scroll_cols = actual_scroll.unwrap_or(cursor_col);
    frame.render_widget(
        Line::from(vec![
            Span::styled(prefix.to_owned(), FOCUSED),
            Span::raw(visible),
        ]),
        area,
    );
    let rel_x = (prefix_cells + cursor_col.saturating_sub(scroll_cols)).min(total_width - 1);
    Some(Position::new(area.x + to_u16(rel_x), area.y))
}

struct SearchDisplayRow {
    line: Line<'static>,
    selectable: Option<(usize, SearchTarget)>,
}

fn build_search_rows(
    app: &App,
    width: usize,
    now: Timestamp,
) -> (Vec<SearchDisplayRow>, Vec<Range<usize>>) {
    let mut rows = Vec::new();
    let mut spans = Vec::new();
    let needle = app.search.query.text().trim();
    let chats = app.search_chat_matches();

    if needle.is_empty() {
        rows.push(SearchDisplayRow {
            line: Line::styled(cut("CHATS", width), HINT),
            selectable: None,
        });
        if chats.is_empty() {
            rows.push(SearchDisplayRow {
                line: Line::styled(cut("  No chats yet", width), HINT),
                selectable: None,
            });
        } else {
            for chat in chats {
                let sel_idx = spans.len();
                let start = rows.len();
                rows.push(SearchDisplayRow {
                    line: chat_line(chat, width, now, &app.tz),
                    selectable: Some((sel_idx, SearchTarget::Chat(chat.id))),
                });
                spans.push(start..rows.len());
            }
        }
        return (rows, spans);
    }

    if !chats.is_empty() {
        rows.push(SearchDisplayRow {
            line: Line::styled(cut("CHATS", width), HINT),
            selectable: None,
        });
        for chat in chats {
            let sel_idx = spans.len();
            let start = rows.len();
            rows.push(SearchDisplayRow {
                line: chat_line(chat, width, now, &app.tz),
                selectable: Some((sel_idx, SearchTarget::Chat(chat.id))),
            });
            spans.push(start..rows.len());
        }
    }

    let messages_header = if app.search.local_fallback {
        "MESSAGES (open chat)"
    } else {
        "MESSAGES"
    };
    rows.push(SearchDisplayRow {
        line: Line::styled(cut(messages_header, width), HINT),
        selectable: None,
    });
    if app.search.debounce_deadline.is_some() || app.search.searching {
        rows.push(SearchDisplayRow {
            line: Line::styled(cut("  Searching…", width), WAITING),
            selectable: None,
        });
    } else if let Some(err) = &app.search.error {
        rows.push(SearchDisplayRow {
            line: Line::styled(
                cut(&format!("  Search failed: {}", one_line(err)), width),
                BAD,
            ),
            selectable: None,
        });
    } else if app.search.results.is_empty() {
        rows.push(SearchDisplayRow {
            line: Line::styled(cut("  No matching messages", width), HINT),
            selectable: None,
        });
    } else {
        for (res_idx, hit) in app.search.results.iter().enumerate() {
            let sel_idx = spans.len();
            let start = rows.len();
            rows.push(SearchDisplayRow {
                line: search_hit_header(hit, width, now, &app.tz),
                selectable: Some((sel_idx, SearchTarget::Message(res_idx))),
            });
            rows.push(SearchDisplayRow {
                line: search_hit_snippet(hit, needle, width),
                selectable: Some((sel_idx, SearchTarget::Message(res_idx))),
            });
            spans.push(start..rows.len());
        }
    }

    (rows, spans)
}

fn draw_search(app: &mut App, frame: &mut Frame, area: Rect) {
    let popup = search_overlay_area(area);
    app.areas.search_overlay = Some(popup);
    if popup.width == 0 || popup.height == 0 {
        return;
    }
    frame.render_widget(Clear, popup);
    let block = pane(Some(" Search ".to_owned()), true);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if let Some(pos) = draw_search_input(
        frame,
        row(inner, 0),
        "> ",
        &app.search.query,
        "Type to search chats & messages…",
    ) {
        frame.set_cursor_position(pos);
    }
    if inner.height < 2 {
        return;
    }
    let width = usize::from(inner.width);
    let list_start = if inner.height >= 3 {
        frame.render_widget(Line::styled("─".repeat(width), HINT), row(inner, 1));
        2
    } else {
        1
    };
    let viewport = usize::from(inner.height) - list_start;
    let now = (app.clock)();
    let (display_rows, spans) = build_search_rows(app, width, now);
    let total_rows = display_rows.len();
    let cursor = if spans.is_empty() {
        0
    } else {
        app.search.cursor.min(spans.len() - 1)
    };
    app.search.cursor = cursor;
    let mut offset = app.search.offset.min(total_rows.saturating_sub(viewport));
    if let Some(span) = spans.get(cursor) {
        if cursor == 0 && span.end <= viewport {
            offset = 0;
        } else if span.start < offset || span.len() > viewport {
            offset = span.start;
        } else if span.end > offset + viewport {
            offset = span.end.saturating_sub(viewport);
        }
    }
    app.search.offset = offset;
    let mut search_rows = Vec::new();
    for (vis_idx, item) in display_rows.iter().skip(offset).take(viewport).enumerate() {
        let rect = row(inner, list_start + vis_idx);
        frame.render_widget(&item.line, rect);
        if let Some((sel_idx, target)) = item.selectable {
            if sel_idx == cursor {
                frame.buffer_mut().set_style(rect, SELECTED);
            }
            search_rows.push((rect, target));
        }
    }
    app.areas.search_rows = search_rows;
}

struct NewChatDisplayRow {
    line: Line<'static>,
    selectable: Option<(usize, NewChatTarget)>,
}

fn build_new_chat_rows(
    app: &App,
    width: usize,
    now: Timestamp,
) -> (Vec<NewChatDisplayRow>, Vec<Range<usize>>) {
    let mut rows = Vec::new();
    let mut spans = Vec::new();
    if let Some(err) = &app.new_chat.error {
        rows.push(NewChatDisplayRow {
            line: Line::styled(cut(&format!("  {}", one_line(err)), width), BAD),
            selectable: None,
        });
    }
    let items = app.new_chat_items();
    if items.is_empty() {
        if app.new_chat.error.is_none() {
            let empty = if app.new_chat.input.text().trim().is_empty() {
                "  Type a phone number, email, or name"
            } else {
                "  No matching chats"
            };
            rows.push(NewChatDisplayRow {
                line: Line::styled(cut(empty, width), HINT),
                selectable: None,
            });
        }
        return (rows, spans);
    }
    for target in items {
        let sel_idx = spans.len();
        let start = rows.len();
        let line = match &target {
            NewChatTarget::Existing(chat_id) => {
                let Some(chat) = app.chats.iter().find(|c| c.id == *chat_id) else {
                    continue;
                };
                chat_line(chat, width, now, &app.tz)
            }
            NewChatTarget::Direct(to) => {
                let room = width.saturating_sub(2);
                let label = cut(&format!("Start new chat with {}", one_line(to)), room);
                Line::from(vec![Span::styled("+ ", FOCUSED), Span::raw(label)])
            }
        };
        rows.push(NewChatDisplayRow {
            line,
            selectable: Some((sel_idx, target)),
        });
        spans.push(start..rows.len());
    }
    (rows, spans)
}

fn draw_new_chat(app: &mut App, frame: &mut Frame, area: Rect) {
    let popup = search_overlay_area(area);
    app.areas.new_chat_overlay = Some(popup);
    if popup.width == 0 || popup.height == 0 {
        return;
    }
    frame.render_widget(Clear, popup);
    let block = pane(Some(" New Chat ".to_owned()), true);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if let Some(pos) = draw_search_input(
        frame,
        row(inner, 0),
        "To: ",
        &app.new_chat.input,
        "phone, email, or name",
    ) {
        frame.set_cursor_position(pos);
    }
    if inner.height < 2 {
        return;
    }
    let width = usize::from(inner.width);
    let list_start = if inner.height >= 3 {
        frame.render_widget(Line::styled("─".repeat(width), HINT), row(inner, 1));
        2
    } else {
        1
    };
    let viewport = usize::from(inner.height) - list_start;
    let now = (app.clock)();
    let (display_rows, spans) = build_new_chat_rows(app, width, now);
    let total_rows = display_rows.len();
    let cursor = if spans.is_empty() {
        0
    } else {
        app.new_chat.cursor.min(spans.len() - 1)
    };
    app.new_chat.cursor = cursor;
    let mut offset = app.new_chat.offset.min(total_rows.saturating_sub(viewport));
    if let Some(span) = spans.get(cursor) {
        if cursor == 0 && span.end <= viewport {
            offset = 0;
        } else if span.start < offset || span.len() > viewport {
            offset = span.start;
        } else if span.end > offset + viewport {
            offset = span.end.saturating_sub(viewport);
        }
    }
    app.new_chat.offset = offset;
    let mut new_chat_rows = Vec::new();
    for (vis_idx, item) in display_rows.iter().skip(offset).take(viewport).enumerate() {
        let rect = row(inner, list_start + vis_idx);
        frame.render_widget(&item.line, rect);
        if let Some((sel_idx, target)) = &item.selectable {
            if *sel_idx == cursor {
                frame.buffer_mut().set_style(rect, SELECTED);
            }
            new_chat_rows.push((rect, target.clone()));
        }
    }
    app.areas.new_chat_rows = new_chat_rows;
}

/// Centered rect for the read-only Thread overlay (~82% width capped to 100, ~82% height),
/// clamped to `screen`.
fn thread_overlay_area(screen: Rect) -> Rect {
    let width = (screen.width.saturating_mul(82) / 100)
        .clamp(36, 100)
        .min(screen.width);
    let height = (screen.height.saturating_mul(82) / 100)
        .max(10)
        .min(screen.height);
    let x = screen.x + screen.width.saturating_sub(width) / 2;
    let y = screen.y + screen.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

fn thread_divider(reply_count: u32, width: u16) -> Line<'static> {
    let label = format_reply_count(reply_count);
    let room = usize::from(width);
    let padded = format!(" {label} ");
    let padded_cells = cells(&padded);
    let text = if padded_cells + 2 <= room {
        let dashes = room - padded_cells;
        let left = dashes / 2;
        let right = dashes - left;
        format!("{}{padded}{}", "─".repeat(left), "─".repeat(right))
    } else {
        cut(&label, room)
    };
    Line::styled(text, HINT).centered()
}

#[allow(clippy::too_many_arguments)]
fn build_thread_rows(
    parent: Option<&MessageView>,
    replies: &[MessageView],
    is_group: bool,
    width: u16,
    now: Timestamp,
    tz: &TimeZone,
    style: MessageStyle,
    images: Option<&ImageStore>,
) -> (Vec<Row>, Vec<Range<usize>>, Vec<PhotoSlot>, Vec<MessageKey>) {
    let mut rows = Vec::new();
    let mut spans = Vec::new();
    let mut photos = Vec::new();
    let mut projected_keys = Vec::new();

    if let Some(parent_msg) = parent {
        let (p_rows, p_spans, p_photos) = messages_rows(
            std::slice::from_ref(parent_msg),
            is_group,
            false,
            false,
            width,
            now,
            tz,
            style,
            images,
            None,
            RenderContext::Thread,
            None,
        );
        rows.extend(p_rows);
        spans.extend(p_spans);
        photos.extend(p_photos);
        projected_keys.push(parent_msg.key);
    } else {
        let missing = cut("Original message not in loaded history", usize::from(width));
        rows.push(Row::across(Line::styled(missing, HINT).centered(), width));
    }

    rows.push(Row::across(Line::default(), width));
    let reply_count = u32::try_from(replies.len()).unwrap_or(u32::MAX);
    rows.push(Row::across(thread_divider(reply_count, width), width));

    if !replies.is_empty() {
        rows.push(Row::across(Line::default(), width));
        let row_offset = rows.len();
        let parent_day = parent.map(|p| tz.to_datetime(p.at).date());
        let (r_rows, r_spans, r_photos) = messages_rows(
            replies,
            is_group,
            false,
            false,
            width,
            now,
            tz,
            style,
            images,
            None,
            RenderContext::Thread,
            parent_day,
        );
        rows.extend(r_rows);
        spans.extend(
            r_spans
                .into_iter()
                .map(|r| (r.start + row_offset)..(r.end + row_offset)),
        );
        photos.extend(r_photos.into_iter().map(|mut p| {
            p.rows = (p.rows.start + row_offset)..(p.rows.end + row_offset);
            p
        }));
        projected_keys.extend(replies.iter().map(|msg| msg.key));
    }

    (rows, spans, photos, projected_keys)
}

fn compute_thread_scroll(
    app: &App,
    projected_keys: &[MessageKey],
    spans: &[Range<usize>],
    selected: Option<&Range<usize>>,
    total: usize,
    height: usize,
    reveal: bool,
) -> (usize, Option<(MessageKey, isize)>) {
    let max_scroll = total.saturating_sub(height);
    let mut scroll = if let Some((key, delta)) = app.thread.scroll_anchor
        && let Some(index) = projected_keys.iter().position(|&k| k == key)
        && let Some(span) = spans.get(index)
    {
        let start = isize::try_from(span.start).unwrap_or(isize::MAX);
        let anchored_top = usize::try_from(start.saturating_add(delta)).unwrap_or(0);
        total.saturating_sub(anchored_top.saturating_add(height))
    } else {
        app.thread.scroll_from_bottom
    }
    .min(max_scroll);
    if reveal && let Some(span) = selected {
        scroll = revealing(span, total, height, scroll);
    }
    let bottom = total - scroll;
    let top = bottom.saturating_sub(height);
    let anchor = if scroll == 0 {
        None
    } else {
        spans
            .iter()
            .enumerate()
            .find(|(_, span)| span.end > top)
            .and_then(|(index, span)| {
                let key = *projected_keys.get(index)?;
                let top = isize::try_from(top).ok()?;
                let start = isize::try_from(span.start).ok()?;
                Some((key, top - start))
            })
    };
    (scroll, anchor)
}

fn draw_thread(app: &mut App, frame: &mut Frame, area: Rect) {
    let reveal = std::mem::take(&mut app.thread.reveal_cursor);
    let popup = thread_overlay_area(area);
    app.areas.thread_overlay = popup;
    if popup.width == 0 || popup.height == 0 {
        return;
    }
    let (is_group, parent, replies) = {
        let is_group = app.conversation.as_ref().is_some_and(|c| c.is_group);
        let (parent, replies) = app.thread_messages();
        (
            is_group,
            parent.cloned(),
            replies.into_iter().cloned().collect::<Vec<_>>(),
        )
    };
    let reply_count = u32::try_from(replies.len()).unwrap_or(u32::MAX);
    frame.render_widget(Clear, popup);
    let mut block = pane(
        Some(format!(" Thread · {} ", format_reply_count(reply_count))),
        true,
    );
    if popup.width >= 12 {
        block = block.title_top(Line::styled(" Esc ", HINT).right_aligned());
    }
    let inner = block.inner(popup);
    app.areas.thread_inner = inner;
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let chrome = frame_chrome(app.message_style, inner.width);
    if let Some(images) = &mut app.images {
        images.ensure_max_cols(MAX_IMAGE_COLS.min(inner.width.saturating_sub(chrome)));
    }
    let now = (app.clock)();
    let (rows, spans, photos, projected_keys) = build_thread_rows(
        parent.as_ref(),
        &replies,
        is_group,
        inner.width,
        now,
        &app.tz,
        app.message_style,
        app.images.as_ref(),
    );
    let cursor = if spans.is_empty() {
        0
    } else {
        app.thread.cursor.min(spans.len() - 1)
    };
    app.thread.cursor = cursor;
    let selected = spans.get(cursor);
    let height = usize::from(inner.height);
    let total = rows.len();
    let (scroll, anchor) = compute_thread_scroll(
        app,
        &projected_keys,
        &spans,
        selected,
        total,
        height,
        reveal,
    );
    app.thread.scroll_from_bottom = scroll;
    app.thread.scroll_anchor = anchor;
    let bottom = total - scroll;
    let viewport = Viewport::new(inner, inner.y, bottom.saturating_sub(height), bottom);
    draw_visible_rows(
        &mut app.areas.thread_placeholders,
        None,
        frame,
        viewport,
        &rows,
        selected,
    );
    let images = app.images.as_mut();
    draw_photos(
        images,
        &mut app.areas.thread_photos,
        frame,
        viewport,
        &photos,
    );
    push_visible_spans(&spans, viewport, &mut app.areas.thread_rows);
}

fn search_hit_date(at: Timestamp, now: Timestamp, tz: &TimeZone) -> String {
    let at = tz.to_datetime(at);
    let today = tz.to_datetime(now).date();
    let format = if at.date() == today {
        "%H:%M"
    } else if at.date().year() == today.year() {
        "%a, %b %-d"
    } else {
        "%b %-d, %Y"
    };
    at.strftime(format).to_string()
}

fn search_hit_header(
    hit: &SearchHitView,
    width: usize,
    now: Timestamp,
    tz: &TimeZone,
) -> Line<'static> {
    let date = search_hit_date(hit.at, now, tz);
    let title = one_line(&hit.chat_title);
    let sender = if hit.from_me {
        Some("you".to_owned())
    } else {
        hit.sender
            .as_deref()
            .filter(|s| *s != hit.chat_title)
            .map(one_line)
    };
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(title, Style::new().add_modifier(Modifier::BOLD)),
    ];
    if let Some(sender) = sender {
        spans.push(Span::styled(GAP, HINT));
        spans.push(Span::styled(sender, FOCUSED));
    }
    spans.push(Span::styled(GAP, HINT));
    spans.push(Span::styled(date, HINT));
    fit(spans, width)
}

/// Parts of a single-line match snippet, keeping synthetic truncation ellipses separate from
/// message text so match highlighting never colors chrome.
struct Snippet {
    leading_ellipsis: bool,
    body: String,
    trailing_ellipsis: bool,
}

/// Prefix of `text` fitting in `width` cells, plus whether a synthetic trailing `"…"` follows
/// (reserving one cell for it when truncated and `width > 0`).
fn cut_parts(text: &str, width: usize) -> (String, bool) {
    if cells(text) <= width {
        return (text.to_owned(), false);
    }
    let room = width.saturating_sub(1);
    let mut shown = String::new();
    let mut used = 0;
    for (_, grapheme, wide) in graphemes(text) {
        if used + wide > room {
            break;
        }
        shown.push_str(grapheme);
        used += wide;
    }
    (shown, width > 0)
}

/// Returns a single-line snippet of `text` within `room` cells, windowing around the first match
/// of `needle` when it would otherwise fall past the right edge.
fn snippet_for_match(text: &str, needle: &str, room: usize) -> Snippet {
    let clean = one_line(text);
    if cells(&clean) <= room {
        return Snippet {
            leading_ellipsis: false,
            body: clean,
            trailing_ellipsis: false,
        };
    }
    let Some(first) = find_matches(&clean, needle).into_iter().next() else {
        let (body, trailing_ellipsis) = cut_parts(&clean, room);
        return Snippet {
            leading_ellipsis: false,
            body,
            trailing_ellipsis,
        };
    };
    let gs = graphemes(&clean);
    let match_end_col: usize = gs
        .iter()
        .take_while(|(start, _, _)| *start < first.end)
        .map(|(_, _, wide)| *wide)
        .sum();
    if match_end_col <= room.saturating_sub(1) || room <= 3 {
        let (body, trailing_ellipsis) = cut_parts(&clean, room);
        return Snippet {
            leading_ellipsis: false,
            body,
            trailing_ellipsis,
        };
    }
    let match_start_col: usize = gs
        .iter()
        .take_while(|(start, _, _)| *start < first.start)
        .map(|(_, _, wide)| *wide)
        .sum();
    let start_col = match_start_col.saturating_sub(room / 3);
    let mut col = 0;
    let mut byte_start = 0;
    for (start, _, wide) in gs {
        if col >= start_col {
            byte_start = start;
            break;
        }
        col += wide;
    }
    if byte_start == 0 {
        let (body, trailing_ellipsis) = cut_parts(&clean, room);
        return Snippet {
            leading_ellipsis: false,
            body,
            trailing_ellipsis,
        };
    }
    let tail = &clean[byte_start..];
    let (body, trailing_ellipsis) = cut_parts(tail, room - 1);
    Snippet {
        leading_ellipsis: true,
        body,
        trailing_ellipsis,
    }
}

fn push_highlighted_snippet(spans: &mut Vec<Span<'static>>, snippet: Snippet, needle: &str) {
    if snippet.leading_ellipsis {
        spans.push(Span::raw("…"));
    }
    if !snippet.body.is_empty() {
        spans.extend(highlight_line(Line::raw(snippet.body), needle, SEARCH_MATCH).spans);
    }
    if snippet.trailing_ellipsis {
        spans.push(Span::raw("…"));
    }
}

fn search_hit_snippet(hit: &SearchHitView, needle: &str, width: usize) -> Line<'static> {
    let indent = "    ";
    let raw = one_line(&hit.text);
    if width <= cells(indent) {
        return Line::raw(cut(&format!("{indent}\"{raw}\""), width));
    }
    let room = width - cells(indent);
    if raw.is_empty() {
        return Line::from(vec![
            Span::raw(indent),
            Span::raw(cut("[attachment]", room)),
        ]);
    }
    if room >= 3 {
        let snippet = snippet_for_match(&raw, needle, room - 2);
        let mut spans = vec![Span::raw(indent), Span::raw("\"")];
        push_highlighted_snippet(&mut spans, snippet, needle);
        spans.push(Span::raw("\""));
        Line::from(spans)
    } else {
        let snippet = snippet_for_match(&raw, needle, room);
        let mut spans = vec![Span::raw(indent)];
        push_highlighted_snippet(&mut spans, snippet, needle);
        Line::from(spans)
    }
}

/// The link's state, then the notice that matters most with the time it came, then the
/// attachment being opened if there is room left for it; cut to `width` cells.
fn status_line(app: &App, width: usize) -> Line<'static> {
    let mut spans = vec![link_span(app)];
    let pressing = [
        Notice::DatabaseUnavailable,
        Notice::SendBlocked,
        Notice::UploadFailed,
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
    if let Some(hint) = &app.status_hint {
        let text = one_line(hint);
        let used: usize = spans.iter().map(|span| cells(&span.content)).sum();
        if used + cells(GAP) + cells(&text) <= width {
            spans.push(Span::raw(GAP));
            spans.push(Span::styled(text, WAITING));
        }
    } else if let Some(activity) = &app.activity {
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
        Notice::UploadFailed => "attachment upload failed",
    }
}

fn activity_text(activity: &Activity) -> String {
    let name = one_line(&activity.name);
    match &activity.state {
        ActivityState::Attachment(AttachmentState::Fetching { done: 0, .. }) => {
            format!("opening {name}…")
        }
        ActivityState::Attachment(AttachmentState::Fetching {
            done,
            total: Some(total),
        }) if *total > 0 => {
            let percent = (done.saturating_mul(100) / total).min(100);
            format!("copying {name} {percent}%")
        }
        ActivityState::Attachment(AttachmentState::Fetching { done, .. }) => {
            format!("copying {name} {}", size(*done))
        }
        ActivityState::Attachment(AttachmentState::Opened) => format!("opened {name}"),
        ActivityState::Attachment(AttachmentState::Failed(error)) => format!("{name}: {error}"),
        ActivityState::PreviewFailed(reason) => format!("{name}: {}", one_line(reason)),
        ActivityState::ChatUnavailable => "couldn't open chat".to_owned(),
        ActivityState::Notice(msg) => one_line(msg),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use jiff::tz::{self, TimeZone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        Event as TermEvent, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    };
    use ratatui::layout::{Margin, Position, Rect};
    use ratatui::style::{Color, Modifier};
    use tapback_core::attach::AttachError;
    use tapback_core::config::MessageStyle;
    use tapback_core::session::{
        Action, AttachmentKind, AttachmentState, AttachmentView, Event, FailReason, LinkState,
        MessageKey, Notice, PreviewState, ReactionCount, ReplyView, SendState,
    };

    use super::{lay_out_draft, list_time, search_overlay_area, status_line};
    use crate::app::{App, Focus, PendingKey, SearchTarget, VimMode};
    use crate::compose::Draft;
    use crate::test_support::{
        app, app_with_images, at, chat, conversation, draw, finish_decodes, message, mine, now,
        photo, screen, text_in,
    };
    use crate::wrap::cells;

    /// The text inside a pane's border (including its horizontal padding), a string per row.
    fn inside(terminal: &Terminal<TestBackend>, pane: Rect) -> Vec<String> {
        text_in(terminal, pane.inner(Margin::new(1, 1)))
    }

    /// The padded content area inside a pane (border + 1-cell horizontal padding inset).
    fn content_area(pane: Rect) -> Rect {
        pane.inner(Margin::new(2, 1))
    }

    /// The text inside a pane's padded content area, a string per row.
    fn content(terminal: &Terminal<TestBackend>, pane: Rect) -> Vec<String> {
        text_in(terminal, content_area(pane))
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
        for style in [MessageStyle::Rail, MessageStyle::Box] {
            for (width, height) in [
                (20, 5),
                (1, 1),
                (2, 3),
                (3, 3),
                (4, 4),
                (5, 5),
                (12, 4),
                (40, 2),
                (0, 0),
            ] {
                for focus in [Focus::List, Focus::Messages, Focus::Compose] {
                    let mut app = seeded();
                    app.message_style = style;
                    app.focus = focus;
                    app.message_cursor = Some(1);
                    app.reveal_cursor = true;
                    app.scroll_from_bottom = u16::MAX;
                    draw(&mut app, width, height);
                }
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
                pane.iter()
                    .any(|row| row.trim().trim_matches('│').trim() == label),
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
        let list = content(&terminal, app.areas.list);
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
            (Notice::UploadFailed, "attachment upload failed"),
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
            "Enter sends · Shift/Alt-Enter or Ctrl-J: new line"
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
            .assert_cursor_position(Position::new(compose.x + 7, compose.y + 1));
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
            .assert_cursor_position(Position::new(compose.x + 8, compose.y + 5));
    }

    #[test]
    fn day_separators_mark_each_new_date() {
        let mut app = app();
        let mut oldest = message(9, "three days ago");
        oldest.at = at("2026-12-06T09:00:00Z");
        let mut yesterday = message(10, "the day before");
        yesterday.at = at("2026-12-08T09:00:00Z");
        let messages = vec![
            oldest,
            yesterday,
            message(11, "first"),
            message(12, "second"),
        ];
        app.on_session(Event::Conversation(Some(conversation(1, messages))));
        let terminal = draw(&mut app, 100, 30);
        let pane = content(&terminal, app.areas.messages);
        let width = usize::from(content_area(app.areas.messages).width);
        for label in [" Sun, Dec 6, 2026 ", " Yesterday ", " Today "] {
            let matches: Vec<&String> = pane.iter().filter(|row| row.contains(label)).collect();
            assert_eq!(matches.len(), 1, "{label} in {pane:#?}");
            assert!(matches[0].starts_with('─') && matches[0].ends_with('─'));
            assert_eq!(cells(matches[0]), width, "{:?}", matches[0]);
        }
    }

    #[test]
    fn mine_sits_right_and_theirs_left() {
        let mut app = app();
        app.message_style = MessageStyle::Rail;
        let mut theirs = message(10, "from them");
        theirs.reactions = vec![ReactionCount {
            kind: "love".to_owned(),
            count: 1,
            mine: false,
        }];
        let mut own = mine(11, "from me");
        own.send_state = Some(SendState::Sent);
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![theirs, own],
        ))));
        let terminal = draw(&mut app, 100, 20);
        let pane = content(&terminal, app.areas.messages);
        assert!(
            pane.iter().any(|row| row.starts_with("▎ from them")),
            "{pane:#?}"
        );
        // Incoming reactions align under body text (2 cells from left edge, inside `▎ `), and
        // count == 1 omits the "1".
        assert!(
            pane.iter()
                .any(|row| row.starts_with("  ❤") && !row.contains("❤ 1")),
            "{pane:#?}"
        );
        assert!(
            pane.iter().any(|row| row.ends_with("from me ▕")),
            "{pane:#?}"
        );
        // Outgoing send state aligns under body text (2 cells from right edge, inside ` ▕`).
        assert!(pane.iter().any(|row| row.ends_with("sent  ")), "{pane:#?}");
        assert!(
            pane.iter().any(|row| row.ends_with("14:00 · You")),
            "{pane:#?}"
        );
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
            pane.iter().any(|row| row.trim() == "Avery Example · 14:00"),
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
        assert_eq!(pane[pane.len() - 2].trim(), "│ only one │");
        assert_eq!(pane.last().map(|row| row.trim()), Some("╰──────────╯"));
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
        // Consecutive same-sender messages within 5 minutes group without blank separator rows.
        assert_eq!(app.scroll_from_bottom, 6 + 2);
        assert!(!app.areas.newest_on_screen);
        // Older messages come in above, which moves nothing.
        app.on_session(Event::Conversation(Some(conversation(
            1,
            (-4..=32)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        ))));
        let older = inside(&draw(&mut app, 100, 20), app.areas.messages);
        assert_eq!((older, app.scroll_from_bottom), (before, 8));
    }

    #[test]
    fn a_view_at_the_bottom_follows_new_messages() {
        let mut app = app();
        many(&mut app, 30);
        draw(&mut app, 100, 20);
        many(&mut app, 32);
        let terminal = draw(&mut app, 100, 20);
        let pane = inside(&terminal, app.areas.messages);
        assert_eq!(pane[pane.len() - 2].trim(), "│ message 32 │");
        assert_eq!(pane.last().map(|row| row.trim()), Some("╰────────────╯"));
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
            app.areas.messages.y + 1 + super::to_u16(super::SCROLLOFF),
            "keeps vertical scrolloff buffer above the selected message"
        );
        app.message_cursor = Some(29);
        app.reveal_cursor = true;
        draw(&mut app, 100, 20);
        assert_eq!(app.scroll_from_bottom, 0);
        // A message already inside the scrolloff margins leaves the view where it is.
        app.scroll_from_bottom = 3;
        app.message_cursor = Some(22);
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
        assert_eq!(
            inside(&terminal, app.areas.messages)[0].trim(),
            "│ row 1  │"
        );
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
            let rail = Position::new(content_area(app.areas.messages).x, rect.y);
            assert!(
                !terminal.backend().buffer()[rail]
                    .modifier
                    .contains(Modifier::REVERSED),
                "accent rail stays unreversed"
            );
            let first = Position::new(content_area(app.areas.messages).x + 2, rect.y);
            terminal.backend().buffer()[first]
                .modifier
                .contains(Modifier::REVERSED)
        };
        assert!(!selected(&mut app));
        app.focus = Focus::Messages;
        assert!(selected(&mut app));
    }

    #[test]
    fn draws_photo_under_caption_and_records_photo_hit_area() {
        let (mut app, backend) = app_with_images();
        let mut theirs = message(10, "look at this");
        let mut p0 = photo("a.jpg");
        p0.preview = PreviewState::Ready(PathBuf::from("/tmp/a.jpg"));
        theirs.attachments = vec![p0];

        let mut mine_msg = mine(11, "hi");
        let mut p1 = photo("b.jpg");
        p1.preview = PreviewState::Ready(PathBuf::from("/tmp/b.jpg"));
        mine_msg.attachments = vec![p1];

        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![theirs, mine_msg],
        ))));
        finish_decodes(&mut app, &backend);
        app.focus = Focus::Messages;
        app.message_cursor = Some(0);

        let terminal = draw(&mut app, 100, 30);
        let buf = terminal.backend().buffer();

        assert_eq!(app.areas.placeholders.len(), 2);
        assert_eq!(app.areas.photos.len(), 2);

        let (cap0, msg0, idx0) = app.areas.placeholders[0];
        let (pic0, pmsg0, pidx0) = app.areas.photos[0];
        assert_eq!((msg0, idx0), (10, 0));
        assert_eq!((pmsg0, pidx0), (10, 0));
        assert_eq!(pic0, Rect::new(cap0.x, cap0.y + 1, 20, 6));

        let (cap1, msg1, idx1) = app.areas.placeholders[1];
        let (pic1, pmsg1, pidx1) = app.areas.photos[1];
        assert_eq!((msg1, idx1), (11, 0));
        assert_eq!((pmsg1, pidx1), (11, 0));
        assert_eq!(pic1, Rect::new(cap1.x, cap1.y + 1, 20, 6));
        assert_eq!(pic1.right(), content_area(app.areas.messages).right() - 2);

        // Image cells carry the rendered picture and are not reversed by SELECTED.
        assert!(
            buf[cap0.as_position()]
                .modifier
                .contains(Modifier::REVERSED)
        );
        for rect in [pic0, pic1] {
            for y in rect.top()..rect.bottom() {
                for x in rect.left()..rect.right() {
                    let cell = &buf[(x, y)];
                    assert_eq!(cell.symbol(), "▓", "at ({x}, {y})");
                    assert!(!cell.modifier.contains(Modifier::REVERSED), "at ({x}, {y})");
                }
            }
        }
        assert_eq!(
            text_in(&terminal, Rect::new(pic0.x, pic0.bottom(), 12, 1)),
            ["look at this"]
        );
        assert_eq!(
            text_in(&terminal, Rect::new(pic1.x, pic1.bottom(), 2, 1)),
            ["hi"]
        );
    }

    #[test]
    fn clips_photo_partially_scrolled_off_top_and_bottom() {
        for style in [MessageStyle::Rail, MessageStyle::Box] {
            let (mut app, backend) = app_with_images();
            app.message_style = style;
            let mut messages: Vec<_> = (1..=5).map(|i| message(i, &format!("top {i}"))).collect();
            let mut mid = message(6, "caption");
            let mut att = photo("mid.jpg");
            att.preview = PreviewState::Ready(PathBuf::from("/tmp/mid.jpg"));
            mid.attachments = vec![att];
            messages.push(mid);
            messages.extend((7..=15).map(|i| message(i, &format!("bot {i}"))));

            app.on_session(Event::Conversation(Some(conversation(1, messages))));
            finish_decodes(&mut app, &backend);

            // Draw at height 14 -> messages pane inner height = 8.
            let mut terminal = draw(&mut app, 100, 14);
            let inner = content_area(app.areas.messages);
            assert_eq!(inner.height, 8);

            // Scroll until photo 6 straddles the top edge of `inner`.
            for scroll in 1..40u16 {
                app.scroll_anchor = None;
                app.scroll_from_bottom = scroll;
                terminal = draw(&mut app, 100, 14);
                if let Some(&(rect, 6, 0)) = app.areas.photos.first()
                    && rect.y == inner.y
                    && rect.height < 6
                {
                    break;
                }
            }
            let &(top_clip, 6, 0) = app.areas.photos.first().expect("top-clipped photo") else {
                unreachable!();
            };
            assert!(top_clip.height > 0 && top_clip.height < 6, "{top_clip:?}");
            assert_eq!(top_clip.y, inner.y);
            assert!(
                !text_in(&terminal, Rect::new(inner.x, inner.y - 1, inner.width, 1))[0]
                    .contains('▓')
            );

            // Scroll further up until photo 6 straddles the bottom edge of `inner`.
            for scroll in (app.scroll_from_bottom + 1)..40 {
                app.scroll_anchor = None;
                app.scroll_from_bottom = scroll;
                terminal = draw(&mut app, 100, 14);
                if let Some(&(rect, 6, 0)) = app.areas.photos.first()
                    && rect.bottom() == inner.bottom()
                    && rect.height < 6
                {
                    break;
                }
            }
            let &(bot_clip, 6, 0) = app.areas.photos.first().expect("bottom-clipped photo") else {
                unreachable!();
            };
            assert!(bot_clip.height > 0 && bot_clip.height < 6, "{bot_clip:?}");
            assert_eq!(bot_clip.bottom(), inner.bottom());
            assert!(
                !text_in(
                    &terminal,
                    Rect::new(inner.x, inner.bottom(), inner.width, 1)
                )[0]
                .contains('▓')
            );

            // Scrolled completely off screen -> no photo hit area and no rendered photo cells.
            app.scroll_anchor = None;
            app.scroll_from_bottom = 0;
            let terminal = draw(&mut app, 100, 14);
            assert_eq!(app.areas.photos, []);
            assert!(
                !inside(&terminal, app.areas.messages)
                    .join("\n")
                    .contains('▓')
            );
        }
    }

    #[test]
    fn scroll_stays_still_when_photo_loads_above_or_below() {
        let (mut app, backend) = app_with_images();
        let make_messages = |p3: PreviewState, p18: PreviewState| {
            (1..=20)
                .map(|id| {
                    let mut m = message(id, &format!("message {id}"));
                    if id == 3 {
                        let mut a = photo("three.jpg");
                        a.preview = p3.clone();
                        m.attachments = vec![a];
                    } else if id == 18 {
                        let mut a = photo("eighteen.jpg");
                        a.preview = p18.clone();
                        m.attachments = vec![a];
                    }
                    m
                })
                .collect()
        };

        let row_of = |pane: &[String], needle: &str| {
            pane.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing from {pane:#?}"))
        };

        app.on_session(Event::Conversation(Some(conversation(
            1,
            make_messages(PreviewState::Loading, PreviewState::Loading),
        ))));
        // Scroll up so message 10 is visible while message 3 sits above and message 18 sits below.
        app.message_style = MessageStyle::Rail;
        app.scroll_from_bottom = 4;
        let before = inside(&draw(&mut app, 100, 20), app.areas.messages);
        let row_before = row_of(&before, "message 10");

        // Photo in message 3 (above viewport) finishes loading.
        app.on_session(Event::Conversation(Some(conversation(
            1,
            make_messages(
                PreviewState::Ready(PathBuf::from("/tmp/three.jpg")),
                PreviewState::Loading,
            ),
        ))));
        finish_decodes(&mut app, &backend);
        let after_above = inside(&draw(&mut app, 100, 20), app.areas.messages);
        assert_eq!(row_of(&after_above, "message 10"), row_before);
        assert_eq!(after_above, before);

        // Photo in message 18 (below viewport) finishes loading.
        app.on_session(Event::Conversation(Some(conversation(
            1,
            make_messages(
                PreviewState::Ready(PathBuf::from("/tmp/three.jpg")),
                PreviewState::Ready(PathBuf::from("/tmp/eighteen.jpg")),
            ),
        ))));
        finish_decodes(&mut app, &backend);
        let after_below = inside(&draw(&mut app, 100, 20), app.areas.messages);
        assert_eq!(row_of(&after_below, "message 10"), row_before);
        assert_eq!(after_below, before);
    }

    #[test]
    fn failed_decode_shows_error_and_opens_original() {
        let (mut app, backend) = app_with_images();
        let corrupt = PathBuf::from("/tmp/corrupt.jpg");
        backend.set_prepare_error(&corrupt, "corrupt scan data");
        let pruned = PathBuf::from("/tmp/pruned.jpg");
        backend.set_dimensions(&pruned, Err("no such file"));

        let mut m0 = message(10, "");
        let mut att0 = photo("corrupt.jpg");
        att0.preview = PreviewState::Ready(corrupt);
        m0.attachments = vec![att0];
        let mut m1 = message(11, "after");
        let mut att1 = photo("pruned.jpg");
        att1.preview = PreviewState::Ready(pruned);
        m1.attachments = vec![att1];

        app.on_session(Event::Conversation(Some(conversation(1, vec![m0, m1]))));
        // `pruned` fails header check immediately (0 rows); `corrupt` reserves 6 rows until decode fails.
        draw(&mut app, 100, 20);
        assert_eq!(app.areas.photos.len(), 1);
        assert_eq!(app.areas.photos[0].1, 10);

        finish_decodes(&mut app, &backend);
        let terminal = draw(&mut app, 100, 20);
        let pane = inside(&terminal, app.areas.messages);
        let cap0 = pane
            .iter()
            .position(|row| row.contains("[photo corrupt.jpg · 1 KB · couldn't load]"))
            .unwrap_or_else(|| panic!("couldn't load caption missing from {pane:#?}"));
        // Zero reserved rows between caption and grouped message 11.
        assert!(pane[cap0 + 1].contains("[photo pruned.jpg · 1 KB · couldn't load]"));
        assert!(pane[cap0 + 2].contains("│ after"), "{pane:#?}");
        assert_eq!(app.areas.photos, []);

        let status_row = &screen(&terminal)[19];
        assert!(
            status_row.contains("corrupt.jpg: corrupt scan data"),
            "{status_row}"
        );

        for (placeholder_idx, message_id) in [(0, 10), (1, 11)] {
            let (cap_rect, got_id, 0) = app.areas.placeholders[placeholder_idx] else {
                panic!("expected placeholder rect {placeholder_idx}");
            };
            assert_eq!(got_id, message_id);
            assert_eq!(
                app.on_input(&TermEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: cap_rect.x,
                    row: cap_rect.y,
                    modifiers: KeyModifiers::NONE,
                })),
                [Action::OpenAttachment {
                    message_id,
                    index: 0,
                }]
            );
            app.focus = Focus::Messages;
            app.message_cursor = Some(placeholder_idx);
            assert_eq!(
                app.on_input(&TermEvent::Key(KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::NONE
                ))),
                [Action::OpenAttachment {
                    message_id,
                    index: 0,
                }]
            );
        }
    }

    #[test]
    fn renders_photos_in_tiny_and_narrow_terminals() {
        let (mut app, backend) = app_with_images();
        let mut theirs = message(10, "hi");
        let mut p0 = photo("a.jpg");
        p0.preview = PreviewState::Ready(PathBuf::from("/tmp/a.jpg"));
        theirs.attachments = vec![p0];
        let mut own = mine(11, "yo");
        let mut p1 = photo("b.jpg");
        p1.preview = PreviewState::Ready(PathBuf::from("/tmp/b.jpg"));
        own.attachments = vec![p1];
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![theirs, own],
        ))));

        for style in [MessageStyle::Rail, MessageStyle::Box] {
            app.message_style = style;
            for width in 1..=40 {
                for height in 1..=15 {
                    draw(&mut app, width, height);
                    finish_decodes(&mut app, &backend);
                    draw(&mut app, width, height);
                }
            }
        }
    }

    #[test]
    fn panes_keep_one_cell_horizontal_padding_and_compose_width_matches() {
        let mut app = seeded();
        let terminal = draw(&mut app, 80, 20);
        for (name, pane) in [
            ("list", app.areas.list),
            ("messages", app.areas.messages),
            ("compose", app.areas.compose),
        ] {
            for (row_idx, row) in inside(&terminal, pane).iter().enumerate() {
                assert!(
                    row.starts_with(' ') && row.ends_with(' '),
                    "{name} row {row_idx} touches border: {row:?}"
                );
            }
        }

        // Compose height calculation uses the padded inner width (`right.width - 4`).
        let compose_inner = usize::from(content_area(app.areas.compose).width);
        app.drafts.insert(
            1,
            Draft::with_text(&"x".repeat(compose_inner), compose_inner),
        );
        draw(&mut app, 80, 20);
        assert_eq!(app.areas.compose.height, 3);

        app.drafts.insert(
            1,
            Draft::with_text(&"x".repeat(compose_inner + 1), compose_inner + 1),
        );
        let terminal = draw(&mut app, 80, 20);
        assert_eq!(app.areas.compose.height, 4);
        assert_eq!(content(&terminal, app.areas.compose)[1].trim(), "x");
    }

    #[test]
    fn groups_consecutive_messages_within_five_minutes_and_splits_otherwise() {
        let mut app = app();
        app.message_style = MessageStyle::Rail;
        let mut m1 = message(1, "first");
        m1.at = at("2026-12-09T14:00:00Z");
        let mut m2 = message(2, "within 5m");
        m2.at = at("2026-12-09T14:05:00Z");
        let mut m3 = message(3, "after 5m");
        m3.at = at("2026-12-09T14:10:01Z");
        let mut m4 = message(4, "other sender");
        m4.sender = Some("Blake Example".to_owned());
        m4.at = at("2026-12-09T14:11:00Z");
        let mut m5 = mine(5, "my reply");
        m5.at = at("2026-12-09T14:11:30Z");
        let mut m6 = mine(6, "my followup");
        m6.at = at("2026-12-09T14:12:00Z");

        let mut group_chat = conversation(1, vec![m1, m2, m3, m4, m5, m6]);
        group_chat.is_group = true;
        app.on_session(Event::Conversation(Some(group_chat)));
        let terminal = draw(&mut app, 100, 30);
        let pane: Vec<String> = content(&terminal, app.areas.messages)
            .into_iter()
            .map(|r| r.trim().to_owned())
            .collect();

        let pos = |needle: &str| {
            pane.iter()
                .position(|row| row == needle)
                .unwrap_or_else(|| panic!("{needle:?} missing from {pane:#?}"))
        };
        // m1 and m2 share one header and have no blank row between them.
        let p_hdr1 = pos("Avery Example · 14:00");
        assert_eq!(pane[p_hdr1 + 1], "▎ first");
        assert_eq!(pane[p_hdr1 + 2], "▎ within 5m");
        // m3 (> 5 min later) gets a blank separator row and a new header.
        assert_eq!(pane[p_hdr1 + 3], "");
        assert_eq!(pane[p_hdr1 + 4], "Avery Example · 14:10");
        assert_eq!(pane[p_hdr1 + 5], "▎ after 5m");
        // m4 (different sender) gets a blank separator row and Blake's header.
        assert_eq!(pane[p_hdr1 + 6], "");
        assert_eq!(pane[p_hdr1 + 7], "Blake Example · 14:11");
        assert_eq!(pane[p_hdr1 + 8], "▎ other sender");
        // m5 and m6 (mine within 5 min) share one outgoing header and no blank row.
        assert_eq!(pane[p_hdr1 + 9], "");
        assert_eq!(pane[p_hdr1 + 10], "14:11 · You");
        assert_eq!(pane[p_hdr1 + 11], "my reply ▕");
        assert_eq!(pane[p_hdr1 + 12], "my followup ▕");

        // Same sender <= 5 min across local midnight still splits into two groups/days.
        let mut late = message(20, "before midnight");
        late.at = at("2026-12-08T23:59:00Z");
        let mut early = message(21, "after midnight");
        early.at = at("2026-12-09T00:01:00Z");
        assert!(!super::same_group(&late, &early, &TimeZone::UTC, false));
        app.on_session(Event::Conversation(Some(conversation(
            2,
            vec![late, early],
        ))));
        let terminal = draw(&mut app, 100, 20);
        let midnight_pane: Vec<String> = content(&terminal, app.areas.messages)
            .into_iter()
            .map(|r| r.trim().to_owned())
            .collect();
        assert!(midnight_pane.iter().any(|r| r.contains(" Yesterday ")));
        assert!(midnight_pane.iter().any(|r| r.contains(" Today ")));
        assert!(midnight_pane.iter().any(|r| r == "23:59"));
        assert!(midnight_pane.iter().any(|r| r == "00:01"));

        // In group chats, messages without a known sender are never grouped together.
        let mut unknown1 = message(30, "mystery one");
        unknown1.sender = None;
        let mut unknown2 = message(31, "mystery two");
        unknown2.sender = None;
        assert!(!super::same_group(
            &unknown1,
            &unknown2,
            &TimeZone::UTC,
            true
        ));
        assert!(super::same_group(
            &unknown1,
            &unknown2,
            &TimeZone::UTC,
            false
        ));
    }

    #[test]
    fn box_style_frames_each_sender_group_and_aligns_photos() {
        let (mut app, backend) = app_with_images();
        app.message_style = MessageStyle::Box;

        let mut m1 = message(10, "first in box");
        let mut p0 = photo("a.jpg");
        p0.preview = PreviewState::Ready(PathBuf::from("/tmp/a.jpg"));
        m1.attachments = vec![p0];
        let m2 = message(11, "second in same box");

        let mut own = mine(12, "boxed reply");
        own.send_state = Some(SendState::Sent);
        let mut p1 = photo("b.jpg");
        p1.preview = PreviewState::Ready(PathBuf::from("/tmp/b.jpg"));
        own.attachments = vec![p1];

        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![m1, m2, own],
        ))));
        finish_decodes(&mut app, &backend);
        app.focus = Focus::Messages;
        app.message_cursor = Some(0);

        let terminal = draw(&mut app, 100, 32);
        let buf = terminal.backend().buffer();
        let pane = content(&terminal, app.areas.messages);

        // Exactly two boxes: one around m1+m2, one around own.
        assert_eq!(
            pane.iter().filter(|r| r.contains('╭')).count(),
            2,
            "{pane:#?}"
        );
        assert_eq!(
            pane.iter().filter(|r| r.contains('╰')).count(),
            2,
            "{pane:#?}"
        );
        assert!(pane.iter().any(|r| r.contains("│ first in box         │")));
        assert!(pane.iter().any(|r| r.contains("│ second in same box   │")));
        assert!(pane.iter().any(|r| r.contains("│ boxed reply          │")));
        assert!(pane.iter().any(|r| r.contains("                 sent │")));

        // Photos sit cleanly inside box walls without touching borders or reversing under SELECTED.
        assert_eq!(app.areas.photos.len(), 2);
        for (idx, (pic, _, _)) in app.areas.photos.iter().enumerate() {
            let (cap, _, _) = app.areas.placeholders[idx];
            assert_eq!((pic.x, pic.y), (cap.x, cap.y + 1));
            for y in pic.top()..pic.bottom() {
                assert_eq!(buf[(pic.left() - 2, y)].symbol(), "│");
                for x in pic.left()..pic.right() {
                    assert_eq!(buf[(x, y)].symbol(), "▓");
                    assert!(!buf[(x, y)].modifier.contains(Modifier::REVERSED));
                }
            }
        }
        // Selected caption inside box is reversed while box border stays unreversed.
        let (cap0, _, _) = app.areas.placeholders[0];
        assert!(
            buf[cap0.as_position()]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !buf[(cap0.x - 2, cap0.y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn replies_are_clearly_highlighted_in_rail_and_box_styles() {
        for style in [MessageStyle::Rail, MessageStyle::Box] {
            let mut app = app();
            app.message_style = style;
            let mut quoted = message(1, "sounds great");
            quoted.reply = Some(ReplyView::Quote("dinner at seven?".to_owned()));
            let mut unknown = mine(2, "agreed");
            unknown.reply = Some(ReplyView::Unknown);
            app.on_session(Event::Conversation(Some(conversation(
                1,
                vec![quoted, unknown],
            ))));

            let terminal = draw(&mut app, 100, 24);
            let pane = content(&terminal, app.areas.messages);
            let buf = terminal.backend().buffer();
            let area = content_area(app.areas.messages);

            let quote_row = pane
                .iter()
                .position(|row| row.contains("↪ │ \"dinner at seven?\""))
                .unwrap_or_else(|| panic!("quote reply missing for {style:?}: {pane:#?}"));
            let unknown_row = pane
                .iter()
                .position(|row| row.contains("↪ │ replying to earlier message"))
                .unwrap_or_else(|| panic!("unknown reply missing for {style:?}: {pane:#?}"));

            // Check that the reply arrow renders in distinct cyan + bold, not plain dim metadata.
            for row_idx in [quote_row, unknown_row] {
                let y = area.y + u16::try_from(row_idx).unwrap();
                let arrow_x = (area.left()..area.right())
                    .find(|&x| buf[(x, y)].symbol() == "↪")
                    .expect("reply arrow cell");
                let cell = &buf[(arrow_x, y)];
                assert_eq!(cell.fg, Color::Cyan, "{style:?}");
                assert!(cell.modifier.contains(Modifier::BOLD), "{style:?}");
            }

            // Narrow terminals never panic when rendering replies in either style.
            for width in [6, 10, 16] {
                draw(&mut app, width, 10);
            }
        }
    }

    #[test]
    fn vim_mode_indicator_in_compose_border() {
        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::Conversation(Some(conversation(1, vec![]))));
        app.focus = Focus::Compose;

        let borders = |app: &mut App| {
            let terminal = draw(app, 80, 20);
            let lines = text_in(&terminal, app.areas.compose);
            (lines[0].clone(), lines.last().unwrap().clone())
        };

        // vim = false: no mode label on compose border.
        let (top, bottom) = borders(&mut app);
        assert!(
            !top.contains("INSERT")
                && !top.contains("NORMAL")
                && !bottom.contains("INSERT")
                && !bottom.contains("NORMAL"),
            "top={top:?} bottom={bottom:?}"
        );

        // vim = true, unfocused compose: no mode label.
        app.vim = true;
        app.focus = Focus::Messages;
        let (top, bottom) = borders(&mut app);
        assert!(
            !top.contains("INSERT")
                && !top.contains("NORMAL")
                && !bottom.contains("INSERT")
                && !bottom.contains("NORMAL"),
            "top={top:?} bottom={bottom:?}"
        );

        // vim = true, focused compose: INSERT, NORMAL, and NORMAL (<pending>) on bottom border only.
        app.focus = Focus::Compose;
        app.vim_mode = VimMode::Insert;
        let (top, bottom) = borders(&mut app);
        assert!(!top.contains("INSERT"), "{top:?}");
        assert!(bottom.contains(" INSERT "), "{bottom:?}");

        app.vim_mode = VimMode::Normal;
        let (top, bottom) = borders(&mut app);
        assert!(!top.contains("NORMAL"), "{top:?}");
        assert!(bottom.contains(" NORMAL "), "{bottom:?}");

        for (pending, expected) in [
            (PendingKey::D, " NORMAL (d) "),
            (PendingKey::C, " NORMAL (c) "),
            (PendingKey::R, " NORMAL (r) "),
            (PendingKey::G, " NORMAL (g) "),
        ] {
            app.pending_key = Some(pending);
            let (top, bottom) = borders(&mut app);
            assert!(!top.contains("NORMAL"), "{pending:?}: {top:?}");
            assert!(bottom.contains(expected), "{pending:?}: {bottom:?}");
        }
    }

    #[test]
    fn metadata_is_dimmed_while_body_text_and_urls_stand_out() {
        let mut app = app();
        let mut msg = message(1, "check https://example.com/path.");
        msg.attachments = vec![photo("pic.jpg")];
        msg.reactions = vec![
            ReactionCount {
                kind: "love".to_owned(),
                count: 1,
                mine: false,
            },
            ReactionCount {
                kind: "like".to_owned(),
                count: 2,
                mine: true,
            },
        ];
        app.on_session(Event::Conversation(Some(conversation(1, vec![msg]))));
        let terminal = draw(&mut app, 100, 20);
        let area = content_area(app.areas.messages);
        let pane = content(&terminal, app.areas.messages);
        let buf = terminal.backend().buffer();

        // Timestamp header is dimmed.
        let hdr_row = pane.iter().position(|r| r.starts_with("14:00")).unwrap();
        let hdr_cell = &buf[(area.x, area.y + u16::try_from(hdr_row).unwrap())];
        assert!(hdr_cell.modifier.contains(Modifier::DIM));

        // Body row: rail is dimmed, plain body text is crisp (not dim), URL is cyan + underlined.
        let body_row = pane
            .iter()
            .position(|r| r.contains("check https://"))
            .unwrap();
        let body_y = area.y + u16::try_from(body_row).unwrap();
        assert!(buf[(area.x, body_y)].modifier.contains(Modifier::DIM));
        let c_x = area.x + 2;
        assert_eq!(buf[(c_x, body_y)].symbol(), "c");
        assert!(!buf[(c_x, body_y)].modifier.contains(Modifier::DIM));
        let url_x = area.x + 8;
        assert_eq!(buf[(url_x, body_y)].symbol(), "h");
        assert_eq!(buf[(url_x, body_y)].fg, Color::Cyan);
        assert!(buf[(url_x, body_y)].modifier.contains(Modifier::UNDERLINED));
        let dot_x = area.x + 32;
        assert_eq!(buf[(dot_x, body_y)].symbol(), ".");
        assert!(!buf[(dot_x, body_y)].modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn chats_known_filter_title_and_empty_states() {
        use crate::test_support::unknown_chat;

        let mut app = app();
        // Known-only while contacts loading and chats empty -> "Loading contacts…"
        app.known_only = true;
        app.on_session(Event::ContactsLoading(true));
        let term = draw(&mut app, 80, 15);
        let all = screen(&term).join("\n");
        assert!(all.contains("Chats · known"), "{all}");
        assert!(all.contains("Loading contacts…"), "{all}");

        // Unknown chats present while contacts still loading -> "Loading contacts…"
        app.on_session(Event::Chats(vec![unknown_chat(1, "+15555550199")]));
        let term = draw(&mut app, 80, 15);
        assert!(inside(&term, app.areas.list)[0].contains("Loading contacts…"));

        // Contacts finished loading, still no known chats -> "No known contacts"
        app.on_session(Event::ContactsLoading(false));
        let term = draw(&mut app, 80, 15);
        assert!(inside(&term, app.areas.list)[0].contains("No known contacts"));
    }

    #[test]
    fn conversation_post_jump_highlights_and_title_match_counts_render() {
        let mut app = app();
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![
                message(1, "meet for Coffee"),
                message(2, "no match here"),
                message(3, "coffee later"),
            ],
        ))));
        app.focus = Focus::Messages;
        app.active_message_search = Some("coffee".to_owned());
        app.message_search_match = Some(1);
        let term = draw(&mut app, 80, 15);
        let header = text_in(&term, app.areas.messages)[0].clone();
        assert!(header.contains("Avery Example · 2/2"), "{header}");

        // Verify highlight background color was painted on matched cells.
        let buf = term.backend().buffer();
        let has_highlight = (app.areas.messages.top()..app.areas.messages.bottom()).any(|y| {
            (app.areas.messages.left()..app.areas.messages.right())
                .any(|x| matches!(buf[(x, y)].bg, Color::Yellow | Color::LightYellow))
        });
        assert!(
            has_highlight,
            "expected search highlight cells in messages pane"
        );

        // When matches exist but no active match is selected, show "{n} matches".
        app.message_search_match = None;
        let term = draw(&mut app, 80, 15);
        assert!(text_in(&term, app.areas.messages)[0].contains("2 matches"));

        // Single match without active selection uses singular "1 match".
        app.active_message_search = Some("later".to_owned());
        let term = draw(&mut app, 80, 15);
        assert!(text_in(&term, app.areas.messages)[0].contains("1 match"));

        // No matches shows "no matches" in the title.
        app.active_message_search = Some("absent".to_owned());
        app.message_search_match = None;
        let term = draw(&mut app, 80, 15);
        assert!(text_in(&term, app.areas.messages)[0].contains("no matches"));

        // OpenChatFailed surfaces "couldn't open chat" in the status line.
        app.on_session(Event::OpenChatFailed { chat_id: 99 });
        assert!(status(&app).contains("couldn't open chat"));
    }

    #[test]
    fn unified_search_overlay_renders_empty_searching_and_error_states() {
        let mut app = app();
        app.search.open = true;

        // Empty query with no chats shows Search title, placeholder, CHATS, and hides MESSAGES.
        let term = draw(&mut app, 80, 24);
        let popup = app.areas.search_overlay.expect("search overlay area");
        let rows = text_in(&term, popup);
        assert!(rows[0].contains(" Search "), "{rows:#?}");
        assert!(
            rows[1].contains("> Type to search chats & messages"),
            "{rows:#?}"
        );
        assert!(rows.iter().any(|r| r.contains("CHATS")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("No chats yet")), "{rows:#?}");
        assert!(!rows.iter().any(|r| r.contains("MESSAGES")), "{rows:#?}");

        // Populated chats with empty query list chats immediately as a switcher.
        let chats: Vec<_> = (1..=20)
            .map(|i| chat(i, &format!("Contact {i:02} Example")))
            .collect();
        app.on_session(Event::Chats(chats));
        let term = draw(&mut app, 80, 24);
        let rows = text_in(&term, app.areas.search_overlay.unwrap());
        assert!(
            rows.iter().any(|r| r.contains("Contact 01 Example")),
            "{rows:#?}"
        );
        assert_eq!(app.areas.search_rows[0].1, SearchTarget::Chat(1));

        // Scrolling cursor down reveals later chats.
        app.search.cursor = 15;
        let term = draw(&mut app, 80, 24);
        let rows = text_in(&term, app.areas.search_overlay.unwrap());
        assert!(
            rows.iter().any(|r| r.contains("Contact 16 Example")),
            "{rows:#?}"
        );

        // Non-empty query while searching shows Searching… under MESSAGES.
        app.search.query.insert("dinner");
        app.search.submitted_query = Some("dinner".to_owned());
        app.search.searching = true;
        app.search.cursor = 0;
        let term = draw(&mut app, 80, 24);
        let text = screen(&term).join("\n");
        assert!(text.contains("MESSAGES"), "{text}");
        assert!(text.contains("Searching…"), "{text}");

        // Unsupported falls back to open-chat search with MESSAGES (open chat) header.
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![message(10, "still on for dinner?")],
        ))));
        app.on_session(Event::SearchResults {
            query: "dinner".to_owned(),
            results: Vec::new(),
            unsupported: true,
            error: None,
        });
        let term = draw(&mut app, 80, 24);
        let text = screen(&term).join("\n");
        assert!(text.contains("MESSAGES (open chat)"), "{text}");
        assert!(text.contains("still on for dinner?"), "{text}");

        // Error state.
        app.on_session(Event::SearchResults {
            query: "dinner".to_owned(),
            results: Vec::new(),
            unsupported: false,
            error: Some("database unavailable".to_owned()),
        });
        let term = draw(&mut app, 80, 24);
        assert!(
            screen(&term)
                .join("\n")
                .contains("Search failed: database unavailable")
        );

        // Empty results state.
        app.on_session(Event::SearchResults {
            query: "dinner".to_owned(),
            results: Vec::new(),
            unsupported: false,
            error: None,
        });
        let term = draw(&mut app, 80, 24);
        assert!(screen(&term).join("\n").contains("No matching messages"));
    }

    #[test]
    fn unified_search_overlay_renders_combined_hits_scrolling_and_tiny_terminals() {
        use crate::test_support::search_hit;

        let mut app = app();
        app.search.open = true;
        app.search.query.insert("dinner");
        app.search.submitted_query = Some("dinner".to_owned());
        app.on_session(Event::Chats(vec![
            chat(1, "Dinner Crew"),
            chat(2, "Book Club"),
        ]));
        let mut own_hit = search_hit(
            2,
            "Book Club",
            20,
            "we talked for a long time and finally picked dinner at seven tonight",
        );
        own_hit.from_me = true;
        own_hit.sender = None;
        own_hit.at = at("2026-12-08T14:20:00Z"); // Tue, Dec 8 (this year)
        let mut group_hit = search_hit(3, "Weekend plans", 21, "meet for dinner");
        group_hit.sender = Some("Alex Example".to_owned());
        group_hit.at = at("2025-11-03T10:00:00Z"); // prior year
        let mut att_hit = search_hit(1, "Dinner Crew", 22, "");
        att_hit.at = now(); // today
        app.on_session(Event::SearchResults {
            query: "dinner".to_owned(),
            results: vec![own_hit, group_hit, att_hit],
            unsupported: false,
            error: None,
        });
        app.search.cursor = 2; // select second message hit
        let term = draw(&mut app, 80, 24);
        let popup = app.areas.search_overlay.unwrap();
        let text = text_in(&term, popup).join("\n");
        assert!(text.contains("CHATS"), "{text}");
        assert!(text.contains("Dinner Crew"), "{text}");
        assert!(text.contains("MESSAGES"), "{text}");
        assert!(text.contains("Book Club · you · Tue, Dec 8"), "{text}");
        assert!(
            text.contains("Weekend plans · Alex Example · Nov 3, 2025"),
            "{text}"
        );
        assert!(text.contains("[attachment]"), "{text}");
        // Verify snippet match highlight painted inside overlay.
        let buf = term.backend().buffer();
        let has_highlight = (popup.top()..popup.bottom())
            .any(|y| (popup.left()..popup.right()).any(|x| buf[(x, y)].bg == Color::Yellow));
        assert!(
            has_highlight,
            "expected highlighted match inside Search overlay"
        );

        // Scrolling back up moves offset cleanly.
        app.search.cursor = 1;
        draw(&mut app, 80, 14);
        app.search.cursor = 0;
        draw(&mut app, 80, 14);

        // Long query with emoji + tiny/narrow terminals (0x0..=45x15) never panic.
        app.search.query.insert(&" very_long_query_👍".repeat(5));
        for width in 0..=45 {
            for height in 0..=15 {
                draw(&mut app, width, height);
            }
        }

        // Huge screen dimensions do not overflow search_overlay_area.
        let huge = search_overlay_area(Rect::new(0, 0, u16::MAX, u16::MAX));
        assert_eq!((huge.width, huge.height), (76, 24));
    }

    #[test]
    fn unified_search_overlay_skips_inline_photo_drawing() {
        let (mut app, backend) = app_with_images();
        let mut msg = message(10, "photo");
        let mut p = photo("a.jpg");
        p.preview = PreviewState::Ready(PathBuf::from("/tmp/a.jpg"));
        msg.attachments = vec![p];
        app.on_session(Event::Conversation(Some(conversation(1, vec![msg]))));
        draw(&mut app, 80, 20);
        finish_decodes(&mut app, &backend);

        // While Search overlay is open, photos are not rendered or recorded as hit areas.
        app.search.open = true;
        let term = draw(&mut app, 80, 20);
        assert_eq!(app.areas.photos, []);
        assert!(!screen(&term).join("\n").contains('▓'));

        // Once closed, photos render normally again.
        app.search.open = false;
        let term = draw(&mut app, 80, 20);
        assert_eq!(app.areas.photos.len(), 1);
        assert!(screen(&term).join("\n").contains('▓'));
    }

    #[test]
    fn search_highlights_preserve_rail_and_box_chrome_and_tiny_terminals() {
        let mut incoming = message(1, "meet for dinner tonight");
        incoming.sender = Some("Dinner Host".to_owned());
        incoming.reply = Some(ReplyView::Quote("dinner plans?".to_owned()));
        incoming.attachments = vec![photo("dinner.jpg")];
        let outgoing = mine(2, "bring dinner dessert");
        let mut conv = conversation(1, vec![incoming, outgoing]);
        conv.is_group = true;

        for style in [MessageStyle::Rail, MessageStyle::Box] {
            let mut app = app();
            app.message_style = style;
            app.vim = true;
            app.on_session(Event::Chats(vec![chat(1, "Plans")]));
            app.on_session(Event::Conversation(Some(conv.clone())));
            app.active_message_search = Some("dinner".to_owned());
            app.message_search_match = Some(0);

            let term = draw(&mut app, 80, 24);
            let buf = term.backend().buffer();
            let area = content_area(app.areas.messages);
            let mut highlighted_body_cells = 0;
            let mut chrome_cells = 0;
            for y in area.y..area.bottom() {
                for x in area.x..area.right() {
                    let cell = &buf[(x, y)];
                    let is_reply_bar = x >= area.x + 2 && buf[(x - 2, y)].symbol() == "↪";
                    let is_chrome = matches!(cell.symbol(), "▎" | "▕" | "╭" | "╮" | "╰" | "╯")
                        || (cell.symbol() == "│" && !is_reply_bar);
                    if is_chrome {
                        chrome_cells += 1;
                        assert!(
                            cell.modifier.contains(Modifier::DIM),
                            "{style:?} chrome cell {:?} lost DIM",
                            cell.symbol()
                        );
                        assert_eq!(
                            cell.bg,
                            Color::Reset,
                            "{style:?} chrome cell {:?} must not be highlighted",
                            cell.symbol()
                        );
                    }
                    if matches!(cell.bg, Color::Yellow | Color::LightYellow) {
                        highlighted_body_cells += 1;
                    }
                }
            }
            assert!(chrome_cells > 0, "{style:?} should draw framing chrome");
            assert!(
                highlighted_body_cells >= 18,
                "{style:?} should highlight matches across sender/reply/caption/body, got {highlighted_body_cells}"
            );
        }

        // Tiny terminals (0x0..=20x8) never panic with Box style, Vim, highlights, and Search modal.
        let mut app = app();
        app.message_style = MessageStyle::Box;
        app.vim = true;
        app.on_session(Event::Chats(vec![chat(1, "Plans")]));
        app.on_session(Event::Conversation(Some(conv)));
        app.active_message_search = Some("dinner".to_owned());
        app.search.open = true;
        app.search.query.insert("dinner");
        for (w, h) in [(0, 0), (1, 1), (4, 3), (10, 5), (20, 8)] {
            draw(&mut app, w, h);
        }
    }

    #[test]
    fn center_cursor_positions_selected_message_near_vertical_middle() {
        let mut app = app();
        app.focus = Focus::Messages;
        let messages: Vec<_> = (1..=30)
            .map(|id| message(id, &format!("message {id}")))
            .collect();

        // Detached slice (has_newer: true): centering places message 15 near vertical middle
        // and overrides any prior scroll_anchor/scroll_from_bottom.
        let mut detached = conversation(1, messages.clone());
        detached.has_newer = true;
        app.on_session(Event::Conversation(Some(detached)));
        app.scroll_from_bottom = 20;
        app.scroll_anchor = Some((MessageKey::Row(3), 0));
        app.message_cursor = Some(15);
        app.center_cursor = true;
        app.reveal_cursor = true;

        let term_detached = draw(&mut app, 100, 16);
        assert_eq!(app.areas.messages.height, 12);
        assert!(!app.center_cursor);
        assert!(!app.reveal_cursor);
        let inner = content_area(app.areas.messages);
        let (rect_detached, _) = app
            .areas
            .message_rows
            .iter()
            .find(|(_, i)| *i == 15)
            .copied()
            .expect("message 15 visible");
        let rel_detached = rect_detached.y - inner.y;
        assert!(
            rel_detached > 1 && rel_detached + 1 < inner.height,
            "expected message 15 near middle of {inner:?}, got y={}",
            rect_detached.y
        );
        let pane_detached = inside(&term_detached, app.areas.messages);

        // Transitioning has_newer true -> false recenters identically.
        let mut attached = conversation(1, messages);
        attached.has_newer = false;
        app.on_session(Event::Conversation(Some(attached)));
        app.message_cursor = Some(15);
        app.center_cursor = true;
        app.reveal_cursor = true;
        let term_attached = draw(&mut app, 100, 16);
        assert!(!app.center_cursor);
        assert!(!app.reveal_cursor);
        let (rect_attached, _) = app
            .areas
            .message_rows
            .iter()
            .find(|(_, i)| *i == 15)
            .copied()
            .expect("message 15 visible after has_newer -> false");
        assert_eq!(rect_attached.y, rect_detached.y);
        assert_eq!(
            inside(&term_attached, app.areas.messages),
            pane_detached,
            "title and viewport should center identically"
        );
    }

    #[test]
    fn scroll_anchor_stays_stationary_when_load_newer_appends_messages() {
        let mut app = app();
        let initial: Vec<_> = (1..=30)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        let mut view = conversation(1, initial);
        view.has_newer = true;
        app.on_session(Event::Conversation(Some(view)));
        assert_eq!(app.scroll_from_bottom, 0);

        let term_before = draw(&mut app, 100, 18);
        assert!(app.scroll_anchor.is_some());
        assert!(app.areas.newest_on_screen);
        let before = inside(&term_before, app.areas.messages);

        // Appending 20 newer messages keeps previously visible messages on the exact same rows.
        let extended: Vec<_> = (1..=50)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        let mut next = conversation(1, extended);
        next.has_newer = true;
        app.on_session(Event::Conversation(Some(next)));

        let term_after = draw(&mut app, 100, 18);
        let after = inside(&term_after, app.areas.messages);
        // Previously visible message rows stay on the exact same rows (in box mode the former
        // closing border row is replaced by message 31 as the same-sender group extends).
        assert_eq!(after[..after.len() - 1], before[..before.len() - 1]);
        assert!(app.scroll_from_bottom > 0);
        assert!(!app.areas.newest_on_screen);

        // Also when LoadNewer reaches the live tail (has_newer flips true -> false) while at the
        // bottom of the detached slice, the previously visible rows remain stationary.
        let mut tail_app = self::app();
        tail_app.message_style = MessageStyle::Rail;
        let mut tail_view = conversation(
            1,
            (1..=30)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        );
        tail_view.has_newer = true;
        tail_app.on_session(Event::Conversation(Some(tail_view)));
        let tail_before = inside(&draw(&mut tail_app, 100, 18), tail_app.areas.messages);
        let mut final_view = conversation(
            1,
            (1..=50)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        );
        final_view.has_newer = false;
        tail_app.on_session(Event::Conversation(Some(final_view)));
        let tail_after = inside(&draw(&mut tail_app, 100, 18), tail_app.areas.messages);
        assert_eq!(tail_after, tail_before);
        assert!(tail_app.scroll_from_bottom > 0);
    }

    #[test]
    fn detached_history_renders_title_cue_and_loading_newer_footer_safely() {
        let mut app = app();
        let mut view = conversation(
            1,
            vec![
                message(1, "first needle"),
                message(2, "second needle"),
                message(3, "plain message"),
            ],
        );
        view.has_newer = true;
        app.on_session(Event::Conversation(Some(view.clone())));

        let term = draw(&mut app, 100, 20);
        let title = text_in(&term, app.areas.messages)[0].clone();
        assert!(
            title.contains("older history (End: latest)"),
            "expected detached title cue in {title:?}"
        );

        // Composed with an active search summary.
        app.active_message_search = Some("needle".to_owned());
        app.message_search_match = Some(0);
        let term = draw(&mut app, 100, 20);
        let title = text_in(&term, app.areas.messages)[0].clone();
        assert!(title.contains("1/2"), "expected match count in {title:?}");
        assert!(
            title.contains("older history (End: latest)"),
            "expected detached title cue alongside search summary in {title:?}"
        );

        // Bottom row shows loading newer messages… when loading_newer is true.
        view.loading_newer = true;
        app.on_session(Event::Conversation(Some(view)));
        let term = draw(&mut app, 100, 20);
        let pane = inside(&term, app.areas.messages);
        assert_eq!(
            pane.last().map(|row| row.trim()),
            Some("loading newer messages…"),
            "{pane:#?}"
        );

        // Tiny terminals never panic when has_newer and loading_newer are true.
        for (w, h) in [(1, 1), (10, 5)] {
            draw(&mut app, w, h);
        }
    }

    #[test]
    fn revealing_keeps_scrolloff_clamps_and_never_oscillates() {
        use super::{SCROLLOFF, revealing};

        // Stepping up leaves SCROLLOFF rows above span.start when room permits.
        let total = 50;
        let height = 16;
        // Viewport currently at bottom: top=34, bottom=50 (scroll=0).
        let scroll = revealing(&(20..21), total, height, 0);
        let top = total - scroll - height;
        assert_eq!(top, 20 - SCROLLOFF);

        // Stepping down leaves SCROLLOFF rows below span.end when room permits.
        let scroll = revealing(&(40..41), total, height, total - height);
        let bottom = total - scroll;
        assert_eq!(bottom, 41 + SCROLLOFF);

        // Clamps cleanly near top and bottom edges.
        let scroll_top = revealing(&(1..2), total, height, 0);
        assert_eq!(total - scroll_top - height, 0);
        let scroll_bot = revealing(&(48..49), total, height, total - height);
        assert_eq!(scroll_bot, 0);

        // Message taller than viewport shows its first row at the top.
        let tall = revealing(&(10..30), total, 8, 0);
        assert_eq!(total - tall - 8, 10);

        // Exhaustive idempotence check across small viewports, tall spans, and all positions:
        // revealing twice must never oscillate.
        for h in 1usize..=10 {
            for len in 1usize..=12 {
                let tot: usize = 25;
                for start in 0..=(tot - len) {
                    let span = start..(start + len);
                    let max_scroll = tot.saturating_sub(h);
                    for initial in [0, max_scroll / 2, max_scroll] {
                        let s1 = revealing(&span, tot, h, initial);
                        assert!(s1 <= max_scroll, "out of range for h={h} len={len}");
                        let s2 = revealing(&span, tot, h, s1);
                        assert_eq!(
                            s1, s2,
                            "oscillated for span={span:?} h={h} initial={initial}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn loading_older_and_newer_banners_stay_visible_on_tall_conversations_without_stray_blank_row()
    {
        // Tall conversation exceeding viewport: scrolling to top and flipping loading_older = true
        // reveals the top banner with no stray blank row before the first day separator.
        let mut app = app();
        let msgs: Vec<_> = (1..=30)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        let mut view = conversation(1, msgs);
        view.has_older = true;
        app.on_session(Event::Conversation(Some(view.clone())));
        app.scroll_from_bottom = u16::MAX;
        draw(&mut app, 100, 18);
        assert!(app.areas.oldest_on_screen);
        assert!(app.scroll_anchor.is_some());

        view.loading_older = true;
        app.on_session(Event::Conversation(Some(view.clone())));
        let term = draw(&mut app, 100, 18);
        let pane = inside(&term, app.areas.messages);
        assert_eq!(pane[0].trim(), "loading older messages…", "{pane:#?}");
        assert!(
            pane[1].contains("Today"),
            "no stray blank row after loading_older banner: {pane:#?}"
        );

        // Scrolling down while loading_older remains true is not snapped back to row 0.
        app.on_input(&TermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: app.areas.messages.x + 2,
            row: app.areas.messages.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        let scrolled = inside(&draw(&mut app, 100, 18), app.areas.messages);
        assert_ne!(scrolled[0].trim(), "loading older messages…");

        // Batched loading_older true -> false (older page arrives before a draw) preserves anchor.
        app.scroll_from_bottom = u16::MAX;
        view.loading_older = false;
        app.on_session(Event::Conversation(Some(view.clone())));
        let before_batch = inside(&draw(&mut app, 100, 18), app.areas.messages);
        let mut loading_batch = view.clone();
        loading_batch.loading_older = true;
        app.on_session(Event::Conversation(Some(loading_batch)));
        let loaded_msgs: Vec<_> = (-19..=30)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        let mut after_batch_view = conversation(1, loaded_msgs);
        after_batch_view.has_older = true;
        app.on_session(Event::Conversation(Some(after_batch_view)));
        let after_batch = inside(&draw(&mut app, 100, 18), app.areas.messages);
        assert!(
            after_batch.iter().any(|r| r.contains("message 1")),
            "batch preserved anchor near message 1: before={before_batch:#?}\nafter={after_batch:#?}"
        );

        // Tall detached history: at bottom (scroll_anchor active), flipping loading_newer = true
        // reveals "loading newer messages…" on the bottom row.
        let mut detached = self::app();
        let mut dview = conversation(
            1,
            (1..=30)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        );
        dview.has_newer = true;
        detached.on_session(Event::Conversation(Some(dview.clone())));
        draw(&mut detached, 100, 18);
        assert!(detached.areas.newest_on_screen);
        assert!(detached.scroll_anchor.is_some());

        dview.loading_newer = true;
        detached.on_session(Event::Conversation(Some(dview)));
        let dterm = draw(&mut detached, 100, 18);
        let dpane = inside(&dterm, detached.areas.messages);
        assert_eq!(
            dpane.last().map(|r| r.trim()),
            Some("loading newer messages…"),
            "{dpane:#?}"
        );
    }

    #[test]
    fn jump_to_latest_and_send_from_detached_history_clear_stale_scroll_anchor_after_draw() {
        // Case 1: JumpToLatest (End) with an intermediate draw before overlapping live tail arrives.
        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        let mut detached = conversation(
            1,
            (1..=30)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        );
        detached.has_newer = true;
        app.opened = Some(1);
        app.on_session(Event::Conversation(Some(detached)));
        app.focus = Focus::Messages;
        draw(&mut app, 100, 18);
        assert!(app.scroll_anchor.is_some());

        // Press End -> JumpToLatest, then draw while detached view is still shown (re-anchors!).
        assert_eq!(
            app.on_input(&TermEvent::Key(KeyEvent::new(
                KeyCode::End,
                KeyModifiers::NONE
            ))),
            [Action::JumpToLatest]
        );
        draw(&mut app, 100, 18);
        assert!(app.scroll_anchor.is_some());

        // Overlapping live tail arrives (messages 15..=45, has_newer = false).
        let live = conversation(
            1,
            (15..=45)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        );
        app.on_session(Event::Conversation(Some(live)));
        assert_eq!(app.scroll_anchor, None);
        assert_eq!(app.scroll_from_bottom, 0);
        let pane = inside(&draw(&mut app, 100, 18), app.areas.messages);
        assert!(
            pane.iter().any(|r| r.contains("message 45")),
            "expected live tail at bottom: {pane:#?}"
        );

        // Case 2: SendText from detached history with intermediate draw before overlapping live tail.
        let mut send_app = self::app();
        send_app.on_session(Event::Link(LinkState::Connected));
        let mut detached2 = conversation(
            1,
            (1..=30)
                .map(|id| message(id, &format!("message {id}")))
                .collect(),
        );
        detached2.has_newer = true;
        send_app.opened = Some(1);
        send_app.on_session(Event::Conversation(Some(detached2)));
        send_app.focus = Focus::Compose;
        draw(&mut send_app, 100, 18);
        send_app
            .drafts
            .insert(1, Draft::with_text("back to live", 12));
        assert_eq!(
            send_app.on_input(&TermEvent::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE
            ))),
            [Action::SendText {
                text: "back to live".to_owned()
            }]
        );
        draw(&mut send_app, 100, 18);
        assert!(send_app.scroll_anchor.is_some());

        let mut live_with_send: Vec<_> = (15..=45)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        live_with_send.push(mine(46, "back to live"));
        send_app.on_session(Event::Conversation(Some(conversation(1, live_with_send))));
        assert_eq!(send_app.scroll_anchor, None);
        let pane2 = inside(&draw(&mut send_app, 100, 18), send_app.areas.messages);
        assert!(
            pane2.iter().any(|r| r.contains("back to live")),
            "expected sent message at live tail: {pane2:#?}"
        );
    }

    #[test]
    fn search_input_cursor_and_clipping_handle_wide_cjk_emoji_and_c1_controls() {
        use super::draw_search_input;

        let render_input = |draft: &Draft, width: u16| -> (String, Position) {
            let backend = TestBackend::new(width, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut pos = None;
            terminal
                .draw(|frame| {
                    pos = draw_search_input(frame, Rect::new(0, 0, width, 1), "> ", draft, "hint");
                })
                .unwrap();
            (screen(&terminal)[0].clone(), pos.unwrap())
        };

        // "a漢ab" (a=0..1, 漢=1..3, a=3..4, b=4..5): cursor on 'b' (byte 5), input_width = 3 (width 5).
        // 'b' must NOT be clipped and cursor must sit directly on 'b'.
        let d1 = Draft::with_text("a漢ab", 5);
        let (row1, pos1) = render_input(&d1, 5);
        assert_eq!(row1.trim_end(), "> ab");
        assert_eq!(pos1, Position::new(3, 0));

        // "a漢b漢": cursor on second '漢' (byte 5), input_width = 4 (width 6).
        // Second '漢' (2 cells) must NOT be clipped and cursor sits on it.
        let d2 = Draft::with_text("a漢b漢", 5);
        let (row2, pos2) = render_input(&d2, 6);
        assert_eq!(row2.trim_end(), "> b漢");
        assert_eq!(pos2, Position::new(3, 0));

        // C1 control char '\u{85}' (2 UTF-8 bytes) turns into 1-byte space; cursor on 'c' (byte 4)
        // must land at column 2 (prefix) + 3 = 5, NOT shifted right to 6.
        let d3 = Draft::with_text("a\u{85}bc", 4);
        let (row3, pos3) = render_input(&d3, 12);
        assert_eq!(row3.trim_end(), "> a bc");
        assert_eq!(pos3, Position::new(5, 0));

        // Multi-codepoint wide emoji grapheme "👍🏻" (8 UTF-8 bytes, 2 cells): cursor alignment
        // and whole-grapheme clipping across cursor positions. `screen()` reads a wide grapheme's
        // second cell as a space, so "👍🏻" at cells 2..4 followed by 'b' at cell 4 reads "> 👍🏻 b".
        let emoji = "a👍🏻b";
        let on_b = Draft::with_text(emoji, "a👍🏻".len());
        let (row4, pos4) = render_input(&on_b, 5);
        assert_eq!(row4.trim_end(), "> 👍🏻 b");
        assert_eq!(pos4, Position::new(4, 0));

        let at_end = Draft::with_text(emoji, emoji.len());
        let (row5, pos5) = render_input(&at_end, 5);
        assert_eq!(row5.trim_end(), "> b");
        assert_eq!(pos5, Position::new(3, 0));

        let on_emoji = Draft::with_text(emoji, 1);
        let (row6, pos6) = render_input(&on_emoji, 4);
        assert_eq!(row6.trim_end(), "> 👍🏻");
        assert_eq!(pos6, Position::new(2, 0));
    }

    #[test]
    fn compose_renders_tabs_and_control_chars_visibly_with_aligned_cursor() {
        use super::lay_out_draft;

        let (rows, pos_on_tab) = lay_out_draft("a\tb", 1, 20);
        assert_eq!(rows, ["a b"]);
        assert_eq!(pos_on_tab, (0, 1));
        assert_eq!(lay_out_draft("a\tb", 2, 20).1, (0, 2));
        assert_eq!(lay_out_draft("a\tb", 3, 20).1, (0, 3));

        // 2-byte C1 control character keeps cursor byte mapping exact.
        let (c1_rows, c1_pos) = lay_out_draft("a\u{85}b", 3, 20);
        assert_eq!(c1_rows, ["a b"]);
        assert_eq!(c1_pos, (0, 2));
    }

    #[test]
    fn snippet_for_match_omits_spurious_leading_ellipsis_and_skips_chrome_highlights() {
        use super::{SEARCH_MATCH, search_hit_snippet, snippet_for_match};
        use crate::test_support::search_hit;

        // Match starts near index 0 so window starts at byte 0: must not prepend "…".
        let snip = snippet_for_match("hi superlongmatchedword here", "superlongmatchedword", 15);
        assert!(
            !snip.leading_ellipsis,
            "spurious leading ellipsis: {:?}",
            snip.body
        );
        assert!(snip.body.starts_with("hi super"), "{:?}", snip.body);
        assert!(snip.trailing_ellipsis);

        // search_hit_snippet never highlights "[attachment]" or enclosing quotes.
        let empty_hit = search_hit(1, "Alex", 10, "");
        let att_line = search_hit_snippet(&empty_hit, "attach", 40);
        assert!(
            att_line.spans.iter().all(|s| s.style.bg.is_none()),
            "falsely highlighted attachment placeholder: {att_line:?}"
        );

        let text_hit = search_hit(1, "Alex", 11, "plain text");
        let quote_line = search_hit_snippet(&text_hit, "\"", 40);
        assert!(
            quote_line.spans.iter().all(|s| s.style.bg.is_none()),
            "falsely highlighted enclosing quotes: {quote_line:?}"
        );

        // Searching literally for "…" does not highlight synthetic leading or trailing truncation
        // ellipses, while still highlighting a literal "…" inside the message text.
        let truncated_no_match = search_hit(1, "Alex", 12, "abcdefghijklmnopqrstuvwxyz0123456789");
        let trunc_line = search_hit_snippet(&truncated_no_match, "…", 20);
        let trunc_text: String = trunc_line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(trunc_text.ends_with("…\""), "{trunc_text:?}");
        assert!(
            trunc_line.spans.iter().all(|s| s.style.bg.is_none()),
            "falsely highlighted synthetic trailing ellipsis: {trunc_line:?}"
        );

        let literal_ellipsis = search_hit(
            1,
            "Alex",
            13,
            "alpha beta gamma delta … epsilon zeta eta theta iota kappa",
        );
        let lit_line = search_hit_snippet(&literal_ellipsis, "…", 30);
        let lit_text: String = lit_line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(lit_text.starts_with("    \"…"), "{lit_text:?}");
        assert!(lit_text.ends_with("…\""), "{lit_text:?}");
        let ellipsis_spans: Vec<_> = lit_line
            .spans
            .iter()
            .filter(|s| s.content.as_ref() == "…")
            .collect();
        assert_eq!(ellipsis_spans.len(), 3, "{lit_line:?}");
        assert!(
            ellipsis_spans[0].style.bg.is_none(),
            "leading synthetic ellipsis highlighted: {lit_line:?}"
        );
        assert_eq!(
            ellipsis_spans[1].style.bg, SEARCH_MATCH.bg,
            "literal ellipsis not highlighted: {lit_line:?}"
        );
        assert!(
            ellipsis_spans[2].style.bg.is_none(),
            "trailing synthetic ellipsis highlighted: {lit_line:?}"
        );
    }

    #[test]
    fn simultaneous_cursor_reveal_and_loading_banners_stay_visible_at_boundaries() {
        // Box mode places message 0 at row 4 (loading banner, day separator, header, top border),
        // past scrolloff; simultaneous reveal_cursor + reveal_loading_older must still show row 0.
        let mut app = app();
        app.message_style = MessageStyle::Box;
        let msgs: Vec<_> = (1..=30)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        let mut view = conversation(1, msgs);
        view.has_older = true;
        app.on_session(Event::Conversation(Some(view.clone())));
        app.scroll_from_bottom = u16::MAX;
        draw(&mut app, 100, 18);
        assert!(app.areas.oldest_on_screen);

        view.loading_older = true;
        app.on_session(Event::Conversation(Some(view.clone())));
        assert!(app.reveal_loading_older);
        app.message_cursor = Some(0);
        app.reveal_cursor = true;
        let pane = inside(&draw(&mut app, 100, 18), app.areas.messages);
        assert_eq!(pane[0].trim(), "loading older messages…", "{pane:#?}");

        // Non-boundary cursor with reveal_cursor + reveal_loading_older reveals the cursor instead
        // of jumping to the top banner.
        app.scroll_from_bottom = 0;
        app.scroll_anchor = None;
        app.message_cursor = Some(15);
        app.reveal_cursor = true;
        app.reveal_loading_older = true;
        let mid_pane = inside(&draw(&mut app, 100, 18), app.areas.messages);
        assert!(
            mid_pane.iter().any(|r| r.contains("message 16")),
            "expected cursor message 16 in view: {mid_pane:#?}"
        );
        assert_ne!(mid_pane[0].trim(), "loading older messages…");

        // Detached history with a multi-line last message in a short viewport (where scrolloff
        // shrinks to 1 and revealing alone stops at the box bottom border): simultaneous
        // reveal_cursor + reveal_loading_newer at message_cursor = Some(last) must show row N-1.
        let mut detached = self::app();
        detached.message_style = MessageStyle::Box;
        let mut dmsgs: Vec<_> = (1..=29)
            .map(|id| message(id, &format!("message {id}")))
            .collect();
        dmsgs.push(message(30, "line one\nline two\nline three\nline four"));
        let mut dview = conversation(1, dmsgs);
        dview.has_newer = true;
        detached.on_session(Event::Conversation(Some(dview.clone())));
        draw(&mut detached, 100, 13);
        assert!(detached.areas.newest_on_screen);
        assert!(detached.scroll_anchor.is_some());

        dview.loading_newer = true;
        detached.on_session(Event::Conversation(Some(dview)));
        assert!(detached.reveal_loading_newer);
        detached.message_cursor = Some(29);
        detached.reveal_cursor = true;
        let dpane = inside(&draw(&mut detached, 100, 13), detached.areas.messages);
        assert_eq!(
            dpane.last().map(|r| r.trim()),
            Some("loading newer messages…"),
            "{dpane:#?}"
        );
    }

    #[test]
    fn tiny_search_overlay_keeps_item_zero_visible() {
        use crate::test_support::search_hit;
        for height in [4, 5] {
            let mut app = app();
            app.on_session(Event::Chats(vec![
                chat(1, "Alex Example"),
                chat(2, "Blake Example"),
            ]));
            app.search.open = true;
            app.search.cursor = 0;

            let term = draw(&mut app, 40, height);
            assert!(
                app.areas
                    .search_rows
                    .iter()
                    .any(|(_, target)| *target == SearchTarget::Chat(1)),
                "height={height} hid chat item 0: areas={:?}\nscreen={:#?}",
                app.areas.search_rows,
                screen(&term)
            );

            // Also with message hits only (no matching chats).
            app.search.query = Draft::with_text("dinner", 6);
            app.search.submitted_query = Some("dinner".to_owned());
            app.search.results = vec![search_hit(1, "Alex Example", 10, "dinner at seven")];
            app.search.cursor = 0;
            let term2 = draw(&mut app, 40, height);
            assert!(
                app.areas
                    .search_rows
                    .iter()
                    .any(|(_, target)| *target == SearchTarget::Message(0)),
                "height={height} hid message item 0: areas={:?}\nscreen={:#?}",
                app.areas.search_rows,
                screen(&term2)
            );
        }
    }

    #[test]
    fn delivery_status_renders_beneath_outgoing_message() {
        use tapback_core::session::DeliveryStatus;

        let read_at = at("2026-12-09T14:30:00Z");
        for (status, expected) in [
            (DeliveryStatus::Read { at: Some(read_at) }, "Read 14:30"),
            (DeliveryStatus::Delivered { at: None }, "Delivered"),
            (DeliveryStatus::SentAsSms, "Sent as SMS"),
            (DeliveryStatus::Failed, "Not delivered"),
        ] {
            let mut app = app();
            let mut msg = mine(1, "on my way");
            msg.delivery = Some(status);
            app.on_session(Event::Conversation(Some(conversation(1, vec![msg]))));
            let term = draw(&mut app, 80, 20);
            let pane = inside(&term, app.areas.messages);
            let msg_row = pane
                .iter()
                .position(|row| row.contains("on my way"))
                .expect("outgoing message row");
            let status_row = pane
                .iter()
                .position(|row| row.contains(expected))
                .unwrap_or_else(|| panic!("expected {expected:?} in pane:\n{pane:#?}"));
            assert!(
                status_row > msg_row,
                "receipt {expected:?} must render beneath message body:\n{pane:#?}"
            );
        }
    }

    #[test]
    fn renders_new_chat_modal_with_candidates_and_new_handle_action() {
        use crate::app::NewChatTarget;

        let mut app = app();
        let mut alex = chat(1, "Alex Example");
        alex.guid = "iMessage;-;+15555550101".to_owned();
        alex.search_terms = "+15555550101 Alex Example".to_owned();
        let mut group = chat(2, "Weekend plans");
        group.is_group = true;
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::Chats(vec![alex, group]));

        // Open modal with empty input -> shows 1:1 candidate (excludes group) and `To:` prompt.
        app.new_chat.open = true;
        let term = draw(&mut app, 90, 24);
        assert!(app.areas.new_chat_overlay.is_some());
        assert_eq!(app.areas.new_chat_rows.len(), 1);
        assert_eq!(app.areas.new_chat_rows[0].1, NewChatTarget::Existing(1));
        let lines = screen(&term);
        assert!(lines.iter().any(|l| l.contains("New Chat")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("To:")), "{lines:#?}");
        assert!(
            lines.iter().any(|l| l.contains("Alex Example")),
            "{lines:#?}"
        );
        assert!(
            lines.iter().all(|l| !l.contains("Start new chat with")),
            "{lines:#?}"
        );

        // Typing a new valid phone number shows the `Start new chat with` action row.
        app.new_chat.input.replace("(555) 555-0199");
        let term = draw(&mut app, 90, 24);
        assert_eq!(
            app.areas.new_chat_rows[0].1,
            NewChatTarget::Direct("(555) 555-0199".to_owned())
        );
        let lines = screen(&term);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Start new chat with (555) 555-0199")),
            "{lines:#?}"
        );

        // Inline validation error renders when present.
        app.new_chat.input.replace("abc");
        app.new_chat.error = Some("Enter a phone number or email address".to_owned());
        let term = draw(&mut app, 90, 24);
        let lines = screen(&term);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Enter a phone number or email address")),
            "{lines:#?}"
        );

        // Tiny terminal 10x5 renders without panic.
        let _ = draw(&mut app, 10, 5);

        // Read-only transient status hint renders on status line.
        app.new_chat.open = false;
        app.status_hint = Some("read-only mode".to_owned());
        let term = draw(&mut app, 90, 24);
        let lines = screen(&term);
        assert!(
            lines.last().unwrap().contains("read-only mode"),
            "{lines:#?}"
        );
    }

    #[test]
    fn renders_virtual_direct_conversation_empty_state_and_pending_send() {
        use tapback_core::session::DirectConversationView;

        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::DirectConversation(Some(DirectConversationView {
            to: "+15555550199".to_owned(),
            messages: Vec::new(),
            can_send: true,
        })));
        app.direct_drafts
            .entry("+15555550199".to_owned())
            .or_default()
            .insert("Hello there");

        let term = draw(&mut app, 100, 24);
        let lines = screen(&term);
        assert!(
            lines.iter().any(|l| l.contains("New chat · +15555550199")),
            "{lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l
                    .contains("Type a message below to start a conversation with +15555550199")),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("Hello there")),
            "{lines:#?}"
        );

        // Pending and failed sends render with their labels inside the virtual direct pane.
        let mut sending = mine(0, "First try");
        sending.key = MessageKey::Local(1);
        sending.send_state = Some(SendState::Sending);
        let mut failed = mine(0, "Second try");
        failed.key = MessageKey::Local(2);
        failed.send_state = Some(SendState::NotSent);
        app.on_session(Event::DirectConversation(Some(DirectConversationView {
            to: "+15555550199".to_owned(),
            messages: vec![sending, failed],
            can_send: true,
        })));

        let term = draw(&mut app, 100, 24);
        let pane_lines = inside(&term, app.areas.messages);
        assert!(
            pane_lines.iter().any(|l| l.contains("First try")),
            "{pane_lines:#?}"
        );
        assert!(
            pane_lines.iter().any(|l| l.contains("sending…")),
            "{pane_lines:#?}"
        );
        assert!(
            pane_lines.iter().any(|l| l.contains("Second try")),
            "{pane_lines:#?}"
        );
        assert!(
            pane_lines.iter().any(|l| l.contains("not sent")),
            "{pane_lines:#?}"
        );
        assert_eq!(app.areas.message_rows.len(), 2);
    }

    #[test]
    fn renders_compose_with_staged_attachment_chip_and_narrow_width() {
        use crate::attach_prompt::StagedAttachment;

        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::Chats(vec![chat(1, "Alex Example")]));
        app.opened = Some(1);
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![message(1, "hello")],
        ))));
        app.focus = Focus::Compose;

        // Baseline compose height without staged attachment.
        draw(&mut app, 80, 24);
        let base_height = app.areas.compose.height;

        // Stage a photo attachment: compose grows by 1 row and shows the chip on row 0.
        app.staged_attachments.insert(
            crate::app::ComposeTarget::Chat(1),
            StagedAttachment {
                path: PathBuf::from("/synthetic/screenshot.png"),
                name: "screenshot.png".to_owned(),
                bytes: 1_200_000,
                kind: AttachmentKind::Photo,
            },
        );
        let mut term = draw(&mut app, 80, 24);
        assert_eq!(app.areas.compose.height, base_height + 1);
        let compose_lines = inside(&term, app.areas.compose);
        assert!(
            compose_lines[0].contains("[photo screenshot.png · 1.2 MB] · Ctrl-X remove"),
            "{compose_lines:#?}"
        );
        let cursor_empty = term.get_cursor_position().unwrap();
        assert_eq!(cursor_empty.y, app.areas.compose.y + 2);

        // With multiline draft, cursor sits on the draft row below the chip.
        app.drafts.insert(1, Draft::with_text("line1\nline2", 11));
        let mut term2 = draw(&mut app, 80, 24);
        assert_eq!(app.areas.compose.height, base_height + 2);
        let cursor_multi = term2.get_cursor_position().unwrap();
        assert_eq!(cursor_multi.y, app.areas.compose.y + 3);

        // Narrow and tiny terminals render safely without panicking.
        for (w, h) in [(12, 6), (4, 4), (20, 4)] {
            draw(&mut app, w, h);
        }
    }

    #[test]
    fn renders_attach_file_modal_with_completions_and_error() {
        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::Chats(vec![chat(1, "Alex Example")]));
        app.opened = Some(1);
        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![message(1, "hello")],
        ))));
        app.attach_prompt.open = true;
        app.attach_prompt.input = Draft::with_text("~/Pictures/a", 12);
        app.attach_prompt.candidates = vec!["alpha.png".to_owned(), "assets/".to_owned()];
        app.attach_prompt.error = Some("file not found".to_owned());

        let term = draw(&mut app, 80, 24);
        let overlay = app
            .areas
            .attach_overlay
            .expect("attach overlay rect recorded");
        let lines = screen(&term).join("\n");
        assert!(lines.contains("Attach file"), "{lines}");
        assert!(lines.contains("~/Pictures/a"), "{lines}");
        assert!(lines.contains("file not found"), "{lines}");
        assert!(lines.contains("alpha.png"), "{lines}");
        assert!(lines.contains("assets/"), "{lines}");
        assert!(overlay.width > 0 && overlay.height > 0);

        // Tiny terminals render safely without panicking.
        for (w, h) in [(12, 6), (4, 4)] {
            draw(&mut app, w, h);
        }

        // Footer advertises both Ctrl-V and Alt-V without truncating even at 80 columns.
        app.attach_prompt.candidates.clear();
        app.attach_prompt.error = None;
        let term = draw(&mut app, 80, 24);
        let footer_lines = screen(&term).join("\n");
        assert!(
            footer_lines.contains("Tab: complete · Ctrl-V/Alt-V: paste image · Esc: cancel"),
            "{footer_lines}"
        );

        // Width 96 gives popup.width == 72, which is one cell shy of the 71-cell wide title plus
        // two border corners, so it falls back to the short title without clipping.
        let narrow_wide_term = draw(&mut app, 96, 24);
        let narrow_wide_lines = screen(&narrow_wide_term).join("\n");
        assert!(
            narrow_wide_lines.contains(" Attach file "),
            "{narrow_wide_lines}"
        );
        assert!(
            !narrow_wide_lines.contains("Attach file (Tab:"),
            "{narrow_wide_lines}"
        );

        // Wide terminals also render the full border title including Ctrl-V/Alt-V.
        let wide_term = draw(&mut app, 104, 24);
        let wide_lines = screen(&wide_term).join("\n");
        assert!(
            wide_lines
                .contains("Attach file (Tab: complete · Ctrl-V/Alt-V: clipboard · Enter: attach)"),
            "{wide_lines}"
        );
    }

    #[test]
    fn renders_compose_chip_in_virtual_direct_chat() {
        use ratatui::crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyModifiers};
        use tapback_core::session::DirectConversationView;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("direct-shot.png");
        std::fs::write(&file, b"synthetic png bytes").unwrap();

        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        app.on_session(Event::DirectConversation(Some(DirectConversationView {
            to: "+15555550199".to_owned(),
            messages: Vec::new(),
            can_send: true,
        })));

        draw(&mut app, 80, 24);
        let base_height = app.areas.compose.height;

        app.on_input(&TermEvent::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        )));
        app.on_input(&TermEvent::Paste(file.display().to_string()));
        app.on_input(&TermEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        let term = draw(&mut app, 80, 24);
        assert_eq!(app.areas.compose.height, base_height + 1);
        let compose_lines = inside(&term, app.areas.compose);
        assert!(
            compose_lines[0].contains("[photo direct-shot.png · 19 B] · Ctrl-X remove"),
            "{compose_lines:#?}"
        );

        for (w, h) in [(12, 6), (4, 4), (20, 4)] {
            draw(&mut app, w, h);
        }
    }

    #[test]
    fn reply_grouping_splits_on_reply_target_and_after_thread_root() {
        for style in [MessageStyle::Box, MessageStyle::Rail] {
            let mut app = app();
            app.message_style = style;

            let mut m0 = mine(10, "parent message");
            m0.at = at("2026-12-09T14:00:00Z");
            m0.thread_id = Some("M0".to_owned());
            m0.thread_reply_count = 2;

            let mut m1 = mine(11, "normal followup");
            m1.at = at("2026-12-09T14:00:10Z");

            let mut m2 = mine(12, "first reply");
            m2.at = at("2026-12-09T14:00:20Z");
            m2.reply = Some(ReplyView::Quote("parent message".to_owned()));
            m2.thread_id = Some("M0".to_owned());
            m2.thread_reply_count = 2;

            let mut m3 = mine(13, "second reply");
            m3.at = at("2026-12-09T14:00:30Z");
            m3.reply = Some(ReplyView::Quote("parent message".to_owned()));
            m3.thread_id = Some("M0".to_owned());
            m3.thread_reply_count = 2;

            let mut m4 = mine(14, "other thread reply");
            m4.at = at("2026-12-09T14:00:40Z");
            m4.reply = Some(ReplyView::Quote("other topic".to_owned()));
            m4.thread_id = Some("M9".to_owned());
            m4.thread_reply_count = 1;

            app.on_session(Event::Conversation(Some(conversation(
                1,
                vec![m0, m1, m2, m3, m4],
            ))));

            let terminal = draw(&mut app, 100, 40);
            let pane: Vec<String> = content(&terminal, app.areas.messages)
                .into_iter()
                .map(|r| r.trim().to_owned())
                .collect();

            // Quote headers: once for M0 reply group (m2+m3), once for m4.
            assert_eq!(
                pane.iter()
                    .filter(|r| r.contains("↪ │ \"parent message\""))
                    .count(),
                1,
                "{style:?}: {pane:#?}"
            );
            assert_eq!(
                pane.iter()
                    .filter(|r| r.contains("↪ │ \"other topic\""))
                    .count(),
                1,
                "{style:?}: {pane:#?}"
            );
            assert_eq!(
                pane.iter().filter(|r| r.contains("↳ 2 replies")).count(),
                2,
                "{style:?}: {pane:#?}"
            );
            assert_eq!(
                pane.iter().filter(|r| r.contains("↳ 1 reply")).count(),
                1,
                "{style:?}: {pane:#?}"
            );

            // 4 visual groups -> 4 headers and (in Box mode) 4 boxes.
            assert_eq!(
                pane.iter().filter(|r| r.contains("14:00 · You")).count(),
                4,
                "{style:?}: {pane:#?}"
            );
            if style == MessageStyle::Box {
                assert_eq!(
                    pane.iter().filter(|r| r.contains('╭')).count(),
                    4,
                    "{pane:#?}"
                );
                assert_eq!(
                    pane.iter().filter(|r| r.contains('╰')).count(),
                    4,
                    "{pane:#?}"
                );
                let p_parent = pane
                    .iter()
                    .position(|r| r.contains("parent message") && !r.contains("↪"))
                    .unwrap();
                assert!(pane[p_parent + 1].contains('╰'), "{pane:#?}");
                assert_eq!(pane[p_parent + 2], "↳ 2 replies", "{pane:#?}");

                let p_second = pane
                    .iter()
                    .position(|r| r.contains("second reply"))
                    .unwrap();
                assert!(pane[p_second + 1].contains('╰'), "{pane:#?}");
                assert_eq!(pane[p_second + 2], "↳ 2 replies", "{pane:#?}");
            } else {
                let p_parent = pane
                    .iter()
                    .position(|r| r.contains("parent message") && !r.contains("↪"))
                    .unwrap();
                assert_eq!(pane[p_parent + 1], "↳ 2 replies", "{pane:#?}");
                let p_first = pane.iter().position(|r| r.contains("first reply")).unwrap();
                let p_second = pane
                    .iter()
                    .position(|r| r.contains("second reply"))
                    .unwrap();
                assert_eq!(p_second, p_first + 1, "{pane:#?}");
                assert_eq!(pane[p_second + 1], "↳ 2 replies", "{pane:#?}");
            }
        }
    }

    #[test]
    fn single_reply_directly_below_parent_does_not_repeat_footer() {
        for style in [MessageStyle::Box, MessageStyle::Rail] {
            let mut app = app();
            app.message_style = style;

            let mut m0 = message(10, "root msg");
            m0.at = at("2026-12-09T14:00:00Z");
            m0.thread_id = Some("M0".to_owned());
            m0.thread_reply_count = 1;

            let mut m1 = mine(11, "single reply");
            m1.at = at("2026-12-09T14:00:10Z");
            m1.reply = Some(ReplyView::Quote("root msg".to_owned()));
            m1.thread_id = Some("M0".to_owned());
            m1.thread_reply_count = 1;

            app.on_session(Event::Conversation(Some(conversation(
                1,
                vec![m0.clone(), m1.clone()],
            ))));
            let terminal = draw(&mut app, 100, 30);
            let pane: Vec<String> = content(&terminal, app.areas.messages)
                .into_iter()
                .map(|r| r.trim().to_owned())
                .collect();
            assert_eq!(
                pane.iter().filter(|r| r.contains("↳ 1 reply")).count(),
                1,
                "{style:?}: {pane:#?}"
            );

            // When another message separates parent and reply, footer appears under both.
            let mut sep = mine(12, "unrelated message");
            sep.at = at("2026-12-09T14:00:05Z");
            app.on_session(Event::Conversation(Some(conversation(
                1,
                vec![m0, sep, m1],
            ))));
            let terminal = draw(&mut app, 100, 30);
            let pane: Vec<String> = content(&terminal, app.areas.messages)
                .into_iter()
                .map(|r| r.trim().to_owned())
                .collect();
            assert_eq!(
                pane.iter().filter(|r| r.contains("↳ 1 reply")).count(),
                2,
                "{style:?}: {pane:#?}"
            );
        }
    }

    #[test]
    fn search_match_on_deduplicated_reply_still_highlights_row() {
        for style in [MessageStyle::Box, MessageStyle::Rail] {
            let mut app = app();
            app.message_style = style;
            app.focus = Focus::Messages;

            let mut r1 = mine(10, "sounds good");
            r1.at = at("2026-12-09T14:00:00Z");
            r1.reply = Some(ReplyView::Quote("dinner plans".to_owned()));
            r1.thread_id = Some("M0".to_owned());
            r1.thread_reply_count = 2;

            let mut r2 = mine(11, "count me in");
            r2.at = at("2026-12-09T14:00:10Z");
            r2.reply = Some(ReplyView::Quote("dinner plans".to_owned()));
            r2.thread_id = Some("M0".to_owned());
            r2.thread_reply_count = 2;

            app.on_session(Event::Conversation(Some(conversation(1, vec![r1, r2]))));
            app.active_message_search = Some("dinner".to_owned());
            assert_eq!(app.message_search_matches(), vec![0, 1]);
            app.message_search_match = Some(1);
            app.message_cursor = Some(1);

            let terminal = draw(&mut app, 100, 24);
            let indices: Vec<usize> = app.areas.message_rows.iter().map(|(_, idx)| *idx).collect();
            assert_eq!(indices, vec![0, 1], "{style:?}");

            let r2_rect = app.areas.message_rows[1].0;
            let row_text = text_in(&terminal, r2_rect).join("\n");
            assert!(row_text.contains("count me in"), "{row_text}");
            // Cursor selection on deduplicated second reply still reverses its text cells.
            let buf = terminal.backend().buffer();
            let reversed = (r2_rect.left()..r2_rect.right())
                .any(|x| buf[(x, r2_rect.y)].modifier.contains(Modifier::REVERSED));
            assert!(reversed, "{style:?}");
        }
    }

    #[test]
    fn thread_trigger_rects_cover_quote_and_footer_lines() {
        for style in [MessageStyle::Box, MessageStyle::Rail] {
            let mut app = app();
            app.message_style = style;

            let mut m0 = message(10, "thread root");
            m0.at = at("2026-12-09T14:00:00Z");
            m0.thread_id = Some("M0".to_owned());
            m0.thread_reply_count = 2;

            let mut m1 = mine(11, "reply one");
            m1.at = at("2026-12-09T14:00:10Z");
            m1.reply = Some(ReplyView::Quote("thread root".to_owned()));
            m1.thread_id = Some("M0".to_owned());
            m1.thread_reply_count = 2;

            let mut m2 = mine(12, "reply two");
            m2.at = at("2026-12-09T14:00:20Z");
            m2.reply = Some(ReplyView::Quote("thread root".to_owned()));
            m2.thread_id = Some("M0".to_owned());
            m2.thread_reply_count = 2;

            app.on_session(Event::Conversation(Some(conversation(1, vec![m0, m1, m2]))));

            let terminal = draw(&mut app, 100, 30);
            assert_eq!(app.areas.thread_triggers.len(), 3, "{style:?}");
            assert_eq!(app.areas.thread_triggers[0].1, "M0");
            assert_eq!(app.areas.thread_triggers[0].2, 0);
            assert_eq!(app.areas.thread_triggers[1].1, "M0");
            assert_eq!(app.areas.thread_triggers[1].2, 1);
            assert_eq!(app.areas.thread_triggers[2].1, "M0");
            assert_eq!(app.areas.thread_triggers[2].2, 2);

            let parent_footer = text_in(&terminal, app.areas.thread_triggers[0].0);
            assert_eq!(parent_footer, vec!["↳ 2 replies".to_owned()], "{style:?}");
            let quote_line = text_in(&terminal, app.areas.thread_triggers[1].0);
            assert_eq!(
                quote_line,
                vec!["↪ │ \"thread root\"".to_owned()],
                "{style:?}"
            );
            let reply_footer = text_in(&terminal, app.areas.thread_triggers[2].0);
            assert_eq!(reply_footer, vec!["↳ 2 replies".to_owned()], "{style:?}");
        }
    }

    #[test]
    fn thread_context_suppresses_reply_quotes_and_footers() {
        let mut r1 = mine(10, "first reply");
        r1.at = at("2026-12-09T14:00:10Z");
        r1.reply = Some(ReplyView::Quote("thread root".to_owned()));
        r1.thread_id = Some("M0".to_owned());
        r1.thread_reply_count = 2;

        let mut r2 = mine(11, "second reply");
        r2.at = at("2026-12-09T14:00:20Z");
        r2.reply = Some(ReplyView::Quote("thread root".to_owned()));
        r2.thread_id = Some("M0".to_owned());
        r2.thread_reply_count = 2;

        for style in [MessageStyle::Box, MessageStyle::Rail] {
            let (rows, spans, _) = super::messages_rows(
                &[r1.clone(), r2.clone()],
                false,
                false,
                false,
                80,
                now(),
                &TimeZone::UTC,
                style,
                None,
                None,
                super::RenderContext::Thread,
                None,
            );
            assert_eq!(spans.len(), 2, "{style:?}");
            let rendered: Vec<String> = rows.iter().map(|r| r.line.to_string()).collect();
            assert!(
                !rendered.iter().any(|l| l.contains("↪ │")),
                "{style:?}: {rendered:#?}"
            );
            assert!(
                !rendered.iter().any(|l| l.contains("↳ ")),
                "{style:?}: {rendered:#?}"
            );
            assert!(
                rows.iter().all(|r| r.thread_trigger.is_none()),
                "{style:?}: thread triggers must not appear inside thread context"
            );
        }
    }

    fn thread_overlay_sample_messages()
    -> (super::MessageView, super::MessageView, super::MessageView) {
        let mut parent = message(10, "parent body text");
        parent.at = at("2026-12-09T14:00:00Z");
        parent.thread_id = Some("M1".to_owned());
        parent.thread_reply_count = 2;

        let mut r1 = mine(11, "first reply text");
        r1.at = at("2026-12-09T14:00:10Z");
        r1.reply = Some(ReplyView::Quote("parent body text".to_owned()));
        r1.thread_id = Some("M1".to_owned());
        r1.thread_reply_count = 2;

        let mut r2 = message(12, "second reply text");
        r2.at = at("2026-12-09T14:00:20Z");
        r2.reply = Some(ReplyView::Quote("parent body text".to_owned()));
        r2.thread_id = Some("M1".to_owned());
        r2.thread_reply_count = 2;

        (parent, r1, r2)
    }

    #[test]
    fn renders_thread_overlay_for_loaded_and_missing_parent_in_box_and_rail_and_narrow_widths() {
        for style in [MessageStyle::Box, MessageStyle::Rail] {
            let (parent, r1, r2) = thread_overlay_sample_messages();

            // Loaded parent case.
            let mut app_loaded = app();
            app_loaded.message_style = style;
            app_loaded.on_session(Event::Conversation(Some(conversation(
                1,
                vec![parent, r1.clone(), r2.clone()],
            ))));
            app_loaded.open_thread("M1".to_owned(), Some(MessageKey::Row(10)));

            let term = draw(&mut app_loaded, 100, 30);
            let modal = text_in(&term, app_loaded.areas.thread_overlay);
            assert!(
                modal[0].contains("Thread · 2 replies"),
                "{style:?}: {:?}",
                modal[0]
            );
            assert!(modal[0].contains("Esc"), "{style:?}: {:?}", modal[0]);

            let inner = text_in(&term, app_loaded.areas.thread_inner);
            let p_parent = inner
                .iter()
                .position(|r| r.contains("parent body text"))
                .unwrap();
            let p_div = inner
                .iter()
                .position(|r| r.contains("─── 2 replies ───"))
                .unwrap();
            let p_r1 = inner
                .iter()
                .position(|r| r.contains("first reply text"))
                .unwrap();
            let p_r2 = inner
                .iter()
                .position(|r| r.contains("second reply text"))
                .unwrap();
            assert!(
                p_parent < p_div && p_div < p_r1 && p_r1 < p_r2,
                "{inner:#?}"
            );
            assert!(
                !inner.iter().any(|r| r.contains("↪ │")),
                "{style:?}: {inner:#?}"
            );
            assert!(
                !inner.iter().any(|r| r.contains("↳ ")),
                "{style:?}: {inner:#?}"
            );

            let narrow = draw(&mut app_loaded, 30, 12);
            assert!(app_loaded.areas.thread_overlay.width <= 30);
            assert!(app_loaded.areas.thread_overlay.height <= 12);
            assert_eq!(screen(&narrow).len(), 12);

            // Missing parent case.
            let mut app_missing = app();
            app_missing.message_style = style;
            let mut mr1 = r1;
            mr1.reply = Some(ReplyView::Unknown);
            mr1.thread_id = Some("M404".to_owned());
            let mut mr2 = r2;
            mr2.reply = Some(ReplyView::Unknown);
            mr2.thread_id = Some("M404".to_owned());

            app_missing.on_session(Event::Conversation(Some(conversation(1, vec![mr1, mr2]))));
            app_missing.open_thread("M404".to_owned(), Some(MessageKey::Row(11)));

            let term = draw(&mut app_missing, 100, 30);
            let inner = text_in(&term, app_missing.areas.thread_inner);
            let p_missing = inner
                .iter()
                .position(|r| r.contains("Original message not in loaded history"))
                .unwrap();
            let p_div = inner
                .iter()
                .position(|r| r.contains("─── 2 replies ───"))
                .unwrap();
            let p_r1 = inner
                .iter()
                .position(|r| r.contains("first reply text"))
                .unwrap();
            let p_r2 = inner
                .iter()
                .position(|r| r.contains("second reply text"))
                .unwrap();
            assert!(
                p_missing < p_div && p_div < p_r1 && p_r1 < p_r2,
                "{style:?}: {inner:#?}"
            );
            assert!(!inner.iter().any(|r| r.contains("↪ │")));
            assert!(!inner.iter().any(|r| r.contains("↳ ")));

            for (w, h) in [(30, 12), (12, 6), (4, 4), (0, 0)] {
                draw(&mut app_missing, w, h);
            }
        }
    }

    #[test]
    fn thread_overlay_skips_main_pane_inline_photos_and_draws_thread_photos() {
        let (mut app, backend) = app_with_images();
        let mut bg = message(10, "background photo");
        let mut bg_photo = photo("bg.jpg");
        bg_photo.preview = PreviewState::Ready(PathBuf::from("/tmp/bg.jpg"));
        bg.attachments = vec![bg_photo];

        let mut parent = message(11, "parent with no photo");
        parent.thread_id = Some("M1".to_owned());
        parent.thread_reply_count = 1;

        let mut reply = mine(12, "reply with photo");
        reply.reply = Some(ReplyView::Quote("parent with no photo".to_owned()));
        reply.thread_id = Some("M1".to_owned());
        reply.thread_reply_count = 1;
        let mut r_photo = photo("reply.jpg");
        r_photo.preview = PreviewState::Ready(PathBuf::from("/tmp/reply.jpg"));
        reply.attachments = vec![r_photo];

        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![bg, parent, reply],
        ))));
        draw(&mut app, 100, 30);
        finish_decodes(&mut app, &backend);

        // Open thread overlay: main pane photos are skipped, thread reply photo draws inside modal.
        app.open_thread("M1".to_owned(), Some(MessageKey::Row(12)));
        draw(&mut app, 100, 30);
        finish_decodes(&mut app, &backend);
        let term = draw(&mut app, 100, 30);
        assert_eq!(app.areas.photos, []);
        assert_eq!(app.areas.thread_photos.len(), 1);
        let (photo_rect, msg_id, idx) = app.areas.thread_photos[0];
        assert_eq!((msg_id, idx), (12, 0));
        assert!(
            app.areas
                .thread_inner
                .contains((photo_rect.x, photo_rect.y).into())
        );
        assert!(text_in(&term, photo_rect).join("\n").contains('▓'));
    }

    #[test]
    fn thread_overlay_missing_parent_top_stays_pinned_across_redraws() {
        let mut app = app();
        let replies: Vec<super::MessageView> = (0..10_i64)
            .map(|i| {
                let mut reply = if i % 2 == 0 {
                    mine(100 + i, &format!("reply row {i}"))
                } else {
                    message(100 + i, &format!("reply row {i}"))
                };
                reply.at = at(&format!("2026-12-09T14:{:02}:00Z", 1 + i));
                reply.reply = Some(ReplyView::Unknown);
                reply.thread_id = Some("M404".to_owned());
                reply.thread_reply_count = 10;
                reply
            })
            .collect();
        app.on_session(Event::Conversation(Some(conversation(1, replies))));
        app.open_thread("M404".to_owned(), Some(MessageKey::Row(109)));

        // Simulate `Home`: jump to top of scrollable missing-parent thread (`top == 0 < span.start`).
        app.thread.cursor = 0;
        app.thread.scroll_from_bottom = usize::MAX;
        app.thread.scroll_anchor = None;
        app.thread.reveal_cursor = false;

        let first = draw(&mut app, 80, 14);
        let first_inner = text_in(&first, app.areas.thread_inner);
        assert!(
            first_inner
                .iter()
                .any(|row| row.contains("Original message not in loaded history")),
            "{first_inner:#?}"
        );
        let scroll_after_first = app.thread.scroll_from_bottom;
        assert!(scroll_after_first > 0);

        // Second draw must preserve `top == 0` instead of shifting down to `spans[0].start`.
        let second = draw(&mut app, 80, 14);
        let second_inner = text_in(&second, app.areas.thread_inner);
        assert_eq!(app.thread.scroll_from_bottom, scroll_after_first);
        assert!(
            second_inner
                .iter()
                .any(|row| row.contains("Original message not in loaded history")),
            "{second_inner:#?}"
        );
    }

    #[test]
    fn thread_overlay_does_not_clobber_image_max_cols_across_frames() {
        let (mut app, backend) = app_with_images();

        let mut parent = message(11, "parent topic");
        parent.thread_id = Some("M1".to_owned());
        parent.thread_reply_count = 1;

        let mut reply = mine(12, "reply with photo");
        reply.reply = Some(ReplyView::Quote("parent topic".to_owned()));
        reply.thread_id = Some("M1".to_owned());
        reply.thread_reply_count = 1;
        let mut r_photo = photo("reply.jpg");
        r_photo.preview = PreviewState::Ready(PathBuf::from("/tmp/reply.jpg"));
        reply.attachments = vec![r_photo];

        app.on_session(Event::Conversation(Some(conversation(
            1,
            vec![parent, reply],
        ))));

        // Width 48 makes main pane inner width (~20) smaller than both MAX_IMAGE_COLS (36) and
        // thread overlay inner width (~35), verifying the thread overlay adapts to its own width
        // without clobbering/churning across subsequent frames.
        draw(&mut app, 48, 24);
        finish_decodes(&mut app, &backend);
        assert_eq!(backend.prepare_calls().len(), 1);
        let main_decode_width = backend.prepare_calls()[0].1.width;

        app.open_thread("M1".to_owned(), Some(MessageKey::Row(12)));
        draw(&mut app, 48, 24);
        finish_decodes(&mut app, &backend);
        assert_eq!(backend.prepare_calls().len(), 2);
        let thread_decode_width = backend.prepare_calls()[1].1.width;
        assert!(
            thread_decode_width > main_decode_width,
            "expected thread modal width ({thread_decode_width}) > main pane width ({main_decode_width})"
        );

        draw(&mut app, 48, 24);
        assert_eq!(app.visible_decode_jobs().len(), 0);
        draw(&mut app, 48, 24);
        assert_eq!(app.visible_decode_jobs().len(), 0);
        assert_eq!(backend.prepare_calls().len(), 2);
    }

    #[test]
    fn thread_overlay_deduplicates_same_day_separator_and_keeps_different_day_separator() {
        // Same-day parent + replies: date separator appears once above parent, not repeated
        // beneath the thread divider.
        let (parent, r1, r2) = thread_overlay_sample_messages();
        let (rows, _, _, _) = super::build_thread_rows(
            Some(&parent),
            &[r1.clone(), r2.clone()],
            false,
            80,
            now(),
            &TimeZone::UTC,
            MessageStyle::Box,
            None,
        );
        let rendered: Vec<String> = rows.iter().map(|r| r.line.to_string()).collect();
        let div_idx = rendered
            .iter()
            .position(|l| l.contains("─── 2 replies ───"))
            .unwrap();
        let today_before = rendered[..div_idx]
            .iter()
            .filter(|l| l.contains("Today"))
            .count();
        let today_after = rendered[div_idx + 1..]
            .iter()
            .filter(|l| l.contains("Today"))
            .count();
        assert_eq!(today_before, 1, "{rendered:#?}");
        assert_eq!(today_after, 0, "{rendered:#?}");

        // Different-day parent (Yesterday) + reply (Today): reply still gets its Today separator.
        let mut earlier_parent = parent;
        earlier_parent.at = at("2026-12-08T14:00:00Z");
        earlier_parent.thread_reply_count = 1;
        let mut next_day_reply = r1;
        next_day_reply.thread_reply_count = 1;
        let (diff_rows, _, _, _) = super::build_thread_rows(
            Some(&earlier_parent),
            &[next_day_reply.clone()],
            false,
            80,
            now(),
            &TimeZone::UTC,
            MessageStyle::Box,
            None,
        );
        let diff_rendered: Vec<String> = diff_rows.iter().map(|r| r.line.to_string()).collect();
        let diff_div = diff_rendered
            .iter()
            .position(|l| l.contains("─── 1 reply ───"))
            .unwrap();
        assert!(
            diff_rendered[..diff_div]
                .iter()
                .any(|l| l.contains("Yesterday")),
            "{diff_rendered:#?}"
        );
        assert!(
            diff_rendered[diff_div + 1..]
                .iter()
                .any(|l| l.contains("Today")),
            "{diff_rendered:#?}"
        );

        // Missing parent: first reply still shows its date separator.
        let (missing_rows, _, _, _) = super::build_thread_rows(
            None,
            &[next_day_reply],
            false,
            80,
            now(),
            &TimeZone::UTC,
            MessageStyle::Box,
            None,
        );
        let missing_rendered: Vec<String> =
            missing_rows.iter().map(|r| r.line.to_string()).collect();
        assert!(
            missing_rendered.iter().any(|l| l.contains("Today")),
            "{missing_rendered:#?}"
        );
    }
}
