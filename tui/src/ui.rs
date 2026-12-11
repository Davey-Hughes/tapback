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
    MessageKey, MessageView, Notice,
};

use crate::app::{Activity, ActivityState, App, Areas, Focus, VimMode};
use crate::images::{ImageStore, MAX_IMAGE_COLS, PhotoKey, visible_image_rect};
use crate::wrap::{
    LineKind, META, WrappedLine, cells, cut, graphemes, header_line, line_cells, one_line, size,
    wrap_message_with,
};

/// The most rows the compose box grows to; a longer draft scrolls inside it.
const COMPOSE_ROWS: usize = 5;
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
    if app.switcher.is_some() {
        draw_switcher(app, frame);
    }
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
    /// Where the row starts, in cells from the pane's inner left edge, and how wide it is drawn.
    x: u16,
    width: u16,
    /// Horizontal cell span within the pane's inner rect highlighted when the row's message is
    /// selected.
    select_x: u16,
    select_width: u16,
    /// Attachment placeholder hit-box: `(x_in_inner, width, message_id, attachment_index)`.
    opens: Option<(u16, u16, i64, usize)>,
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
    let reveal = std::mem::take(&mut app.reveal_cursor);
    let focused = app.focus == Focus::Messages;
    let Some(conversation) = &app.conversation else {
        app.scroll_anchor = None;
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
        if let Some(images) = &mut app.images {
            images.set_visible(std::iter::empty());
        }
        return;
    }
    let chrome = frame_chrome(app.message_style, inner.width);
    if let Some(images) = &mut app.images {
        images.ensure_max_cols(MAX_IMAGE_COLS.min(inner.width.saturating_sub(chrome)));
    }
    let now = (app.clock)();
    let (rows, spans, photos) = conversation_rows(
        conversation,
        inner.width,
        now,
        &app.tz,
        app.message_style,
        app.images.as_ref(),
    );
    let height = usize::from(inner.height);
    let total = rows.len();
    let scroll = compute_scroll(app, conversation, &spans, total, height, reveal);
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
    for (offset, (index, row)) in rows.iter().enumerate().skip(top).take(height).enumerate() {
        let y = first_y + to_u16(offset);
        let rect = Rect::new(
            inner.x + row.x,
            y,
            row.width.min(inner.width.saturating_sub(row.x)),
            1,
        );
        frame.render_widget(&row.line, rect);
        if !row.is_image
            && row.select_width > 0
            && selected.is_some_and(|span| span.contains(&index))
        {
            let sel = Rect::new(
                inner.x + row.select_x,
                y,
                row.select_width
                    .min(inner.width.saturating_sub(row.select_x)),
                1,
            );
            frame.buffer_mut().set_style(sel, SELECTED);
        }
        if let Some((ox, ow, message_id, attachment)) = row.opens {
            let hit = Rect::new(inner.x + ox, y, ow.min(inner.width.saturating_sub(ox)), 1);
            if hit.width > 0 {
                app.areas.placeholders.push((hit, message_id, attachment));
            }
        }
    }
    draw_photos(app, frame, inner, first_y, top, bottom, &photos);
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

fn compute_scroll(
    app: &App,
    conversation: &ConversationView,
    spans: &[Range<usize>],
    total: usize,
    height: usize,
    reveal: bool,
) -> usize {
    // When scrolled up, preserve the anchored top message's screen row across photo loads and
    // arrivals above or below; at the bottom (`scroll_from_bottom == 0`), follow new messages.
    let mut scroll = if app.scroll_from_bottom > 0
        && let Some((key, delta)) = app.scroll_anchor
        && let Some(index) = conversation.messages.iter().position(|m| m.key == key)
        && let Some(span) = spans.get(index)
    {
        let start = isize::try_from(span.start).unwrap_or(isize::MAX);
        let anchored_top = usize::try_from(start.saturating_add(delta)).unwrap_or(0);
        total.saturating_sub(anchored_top.saturating_add(height))
    } else {
        usize::from(app.scroll_from_bottom)
    }
    .min(total.saturating_sub(height));
    if reveal && let Some(span) = app.message_cursor.and_then(|index| spans.get(index)) {
        scroll = revealing(span, total, height, scroll);
    }
    scroll
}

fn top_scroll_anchor(
    conversation: &ConversationView,
    spans: &[Range<usize>],
    top: usize,
    scroll: usize,
) -> Option<(MessageKey, isize)> {
    if scroll == 0 {
        return None;
    }
    let (index, span) = spans.iter().enumerate().find(|(_, span)| span.end > top)?;
    let key = conversation.messages.get(index)?.key;
    let top = isize::try_from(top).ok()?;
    let start = isize::try_from(span.start).ok()?;
    Some((key, top - start))
}

fn draw_photos(
    app: &mut App,
    frame: &mut Frame,
    inner: Rect,
    first_y: u16,
    top: usize,
    bottom: usize,
    photos: &[PhotoSlot],
) {
    let Some(images) = &mut app.images else {
        return;
    };
    let buf_area = *frame.buffer_mut().area();
    let Ok(top_offset) = isize::try_from(first_y.saturating_sub(inner.y)) else {
        return;
    };
    let mut visible = Vec::new();
    for slot in photos {
        if slot.rows.end <= top || slot.rows.start >= bottom {
            continue;
        }
        let Some(rel_y) = isize::try_from(slot.rows.start)
            .ok()
            .zip(isize::try_from(top).ok())
            .and_then(|(start, top)| i16::try_from(top_offset + (start - top)).ok())
        else {
            continue;
        };
        let Ok(x) = i16::try_from(slot.x) else {
            continue;
        };
        if let Some(rect) = visible_image_rect(inner, (x, rel_y), slot.size, buf_area) {
            visible.push(slot.key);
            images.render(slot.key, inner, (x, rel_y), frame.buffer_mut());
            app.areas.photos.push((rect, slot.key.0, slot.key.1));
        }
    }
    images.set_visible(visible);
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

/// Whether `next` joins `prev`'s visual sender group: same side, matching sender, same local
/// calendar day, and within five minutes.
fn same_group(prev: &MessageView, next: &MessageView, tz: &TimeZone, is_group: bool) -> bool {
    if prev.from_me != next.from_me {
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
    from_me: bool,
    lines: Vec<WrappedLine>,
    photo_sizes: Vec<Option<Size>>,
}

fn prepare_group_messages(
    group: &[MessageView],
    wrap_width: u16,
    images: Option<&ImageStore>,
) -> Vec<PreparedMessage> {
    group
        .iter()
        .map(|message| {
            let message_id = match message.key {
                MessageKey::Row(id) => Some(id),
                MessageKey::Local(_) => None,
            };
            let mut lines = if let Some(store) = images {
                wrap_message_with(message, wrap_width, true, |idx| {
                    message_id.is_some_and(|id| store.failed((id, idx)))
                })
                .lines
            } else {
                wrap_message_with(message, wrap_width, false, |_| false).lines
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
                from_me: message.from_me,
                lines,
                photo_sizes,
            }
        })
        .collect()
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
) -> (Vec<Row>, Vec<Range<usize>>, Vec<PhotoSlot>) {
    let mut rows = Vec::new();
    let mut spans = Vec::with_capacity(conversation.messages.len());
    let mut photos = Vec::new();
    if conversation.loading_older {
        let loading = cut("loading older messages…", usize::from(width));
        rows.push(Row::across(Line::styled(loading, HINT).centered(), width));
    }
    // A fifth of the pane is left over, so that the user's messages, on the right, and others',
    // on the left, read apart.
    let max_block = width - width / 5;
    let chrome = frame_chrome(style, width);
    let wrap_width = max_block.saturating_sub(chrome).max(1);
    let today = tz.to_datetime(now).date();
    let mut last_day = None;
    let mut start = 0;
    while start < conversation.messages.len() {
        let mut end = start + 1;
        while end < conversation.messages.len()
            && same_group(
                &conversation.messages[end - 1],
                &conversation.messages[end],
                tz,
                conversation.is_group,
            )
        {
            end += 1;
        }
        let group = &conversation.messages[start..end];
        if !rows.is_empty() {
            rows.push(Row::across(Line::default(), width));
        }
        let day = tz.to_datetime(group[0].at).date();
        if last_day != Some(day) {
            rows.push(Row::across(separator(day, today, width), width));
            last_day = Some(day);
        }
        let time = tz.to_datetime(group[0].at).strftime("%H:%M").to_string();
        let header = header_line(&group[0], max_block, conversation.is_group, &time);
        let header_width = line_cells(&header).min(usize::from(width));
        let header_x = if group[0].from_me {
            usize::from(width).saturating_sub(header_width)
        } else {
            0
        };
        rows.push(Row::plain(header, to_u16(header_x), to_u16(header_width)));
        let prepared = prepare_group_messages(group, wrap_width, images);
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
        start = end;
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
                rows.push(Row {
                    line: framed,
                    x: to_u16(block_x),
                    width: to_u16(block_width),
                    select_x: to_u16(content_x),
                    select_width: to_u16(content_width),
                    opens,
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
            rows.push(Row {
                line: Line::from(spans_vec),
                x: to_u16(box_x),
                width: to_u16(box_width),
                select_x: to_u16(box_x + 1),
                select_width: to_u16(content_width + 2),
                opens,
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
            rows.push(Row {
                line,
                x: to_u16(x),
                width: to_u16(row_width),
                select_x: to_u16(x),
                select_width: to_u16(row_width),
                opens,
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
    let focused = app.focus == Focus::Compose;
    let block = pane(compose_title(app, focused), focused);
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
    if focused
        && app.switcher.is_none()
        && let Some((cursor_row, column)) = compose.cursor
    {
        // A cursor after a full row's last cell would land on the border: it stays on that cell.
        let x = inner.x + column.min(inner.width - 1);
        let y = inner.y + to_u16(cursor_row - first);
        frame.set_cursor_position(Position::new(x, y));
    }
}

/// Centered rect for the `Ctrl-K` quick-switcher overlay, clamped so it fits even in tiny screens.
fn switcher_area(screen: Rect) -> Rect {
    let width = (screen.width.saturating_mul(3) / 5)
        .clamp(30, 60)
        .min(screen.width);
    let height = (screen.height.saturating_mul(3) / 5)
        .clamp(8, 16)
        .min(screen.height);
    let x = screen.x + screen.width.saturating_sub(width) / 2;
    let y = screen.y + screen.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

/// Tail of `text` fitting within `width` cells, used so a long search query stays visible at the
/// typing end.
fn tail_cells(text: &str, width: usize) -> String {
    let parts = graphemes(text);
    let mut used = 0;
    let mut start = parts.len();
    for (index, &(_, _, wide)) in parts.iter().enumerate().rev() {
        if used + wide > width {
            break;
        }
        used += wide;
        start = index;
    }
    parts[start..].iter().map(|&(_, g, _)| g).collect()
}

fn draw_switcher(app: &mut App, frame: &mut Frame) {
    let popup = switcher_area(frame.area());
    app.areas.switcher = Some(popup);
    if popup.width == 0 || popup.height == 0 {
        return;
    }
    frame.render_widget(Clear, popup);
    let block = pane(Some(" Switch Chat ".to_owned()), true);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let query = app
        .switcher
        .as_ref()
        .map_or_else(String::new, |s| one_line(&s.query));
    let width = usize::from(inner.width);
    let input_rect = row(inner, 0);
    let cursor_x = if width <= 2 {
        let shown = cut(&format!("> {query}"), width);
        frame.render_widget(Line::raw(shown), input_rect);
        inner.x + inner.width - 1
    } else if query.is_empty() {
        let hint = cut("Type to filter…", width - 2);
        frame.render_widget(
            Line::from(vec![Span::styled("> ", FOCUSED), Span::styled(hint, HINT)]),
            input_rect,
        );
        inner.x + 2
    } else {
        let shown = tail_cells(&query, width - 2);
        let used = cells(&shown);
        frame.render_widget(
            Line::from(vec![Span::styled("> ", FOCUSED), Span::raw(shown)]),
            input_rect,
        );
        inner.x + to_u16(2 + used).min(inner.width - 1)
    };
    frame.set_cursor_position(Position::new(cursor_x, inner.y));

    if inner.height < 2 {
        return;
    }
    let list_start = if inner.height >= 3 {
        frame.render_widget(Line::styled("─".repeat(width), HINT), row(inner, 1));
        2
    } else {
        1
    };
    let rows = usize::from(inner.height) - list_start;
    let matches: Vec<usize> = app
        .switcher_matches()
        .into_iter()
        .map(|(index, _)| index)
        .collect();
    if matches.is_empty() {
        frame.render_widget(
            Line::styled(cut("no matching chats", width), HINT),
            row(inner, list_start),
        );
        return;
    }
    let (cursor, offset) = {
        let switcher = app
            .switcher
            .as_mut()
            .expect("draw_switcher called while switcher is open");
        let cursor = switcher.cursor.min(matches.len() - 1);
        let offset = switcher
            .offset
            .min(matches.len().saturating_sub(rows))
            .min(cursor)
            .max((cursor + 1).saturating_sub(rows));
        switcher.cursor = cursor;
        switcher.offset = offset;
        (cursor, offset)
    };
    let now = (app.clock)();
    for (visible_index, &chat_index) in matches.iter().enumerate().skip(offset).take(rows) {
        let chat = &app.chats[chat_index];
        let rect = row(inner, list_start + (visible_index - offset));
        frame.render_widget(chat_line(chat, width, now, &app.tz), rect);
        if visible_index == cursor {
            frame.buffer_mut().set_style(rect, SELECTED);
        }
        app.areas.switcher_rows.push((rect, chat.id));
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
        Notice, PreviewState, ReactionCount, ReplyView, SendState,
    };

    use super::{lay_out_draft, list_time, status_line, switcher_area};
    use crate::app::{App, Focus, PendingKey, Switcher, VimMode};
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
        // Incoming reactions align under body text (2 cells from left edge, inside `▎ `).
        assert!(pane.iter().any(|row| row.starts_with("  ❤ 1")), "{pane:#?}");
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
        assert_eq!(pane.last().map(|row| row.trim()), Some("▎ only one"));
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
        assert_eq!(pane.last().map(|row| row.trim()), Some("▎ message 32"));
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
        app.message_cursor = Some(25);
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
        assert_eq!(inside(&terminal, app.areas.messages)[0].trim(), "▎ row 1");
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
        assert_eq!(pane[cap0 + 2].trim(), "▎ after");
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

        // vim = false: no mode label on compose border.
        let top_border = |app: &mut App| {
            let terminal = draw(app, 80, 20);
            text_in(&terminal, app.areas.compose)[0].clone()
        };
        let plain = top_border(&mut app);
        assert!(
            !plain.contains("INSERT") && !plain.contains("NORMAL"),
            "{plain}"
        );

        // vim = true, unfocused compose: no mode label.
        app.vim = true;
        app.focus = Focus::Messages;
        let unfocused = top_border(&mut app);
        assert!(
            !unfocused.contains("INSERT") && !unfocused.contains("NORMAL"),
            "{unfocused}"
        );

        // vim = true, focused compose: INSERT, NORMAL, and NORMAL (<pending>).
        app.focus = Focus::Compose;
        app.vim_mode = VimMode::Insert;
        assert!(top_border(&mut app).contains(" INSERT "));

        app.vim_mode = VimMode::Normal;
        assert!(top_border(&mut app).contains(" NORMAL "));

        for (pending, expected) in [
            (PendingKey::D, " NORMAL (d) "),
            (PendingKey::C, " NORMAL (c) "),
            (PendingKey::R, " NORMAL (r) "),
            (PendingKey::G, " NORMAL (g) "),
        ] {
            app.pending_key = Some(pending);
            let border = top_border(&mut app);
            assert!(border.contains(expected), "{pending:?}: {border}");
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
    fn quick_switcher_renders_overlay_filtering_and_tiny_terminals() {
        let mut app = app();
        app.on_session(Event::Link(LinkState::Connected));
        let chats: Vec<_> = (1..=20)
            .map(|i| chat(i, &format!("Contact {i:02} Example")))
            .collect();
        app.on_session(Event::Chats(chats));
        app.switcher = Some(Switcher::default());

        let terminal = draw(&mut app, 80, 24);
        let popup = app.areas.switcher.expect("switcher popup area");
        let rows = text_in(&terminal, popup);
        assert!(rows[0].contains(" Switch Chat "), "{rows:#?}");
        assert!(rows[1].contains("> Type to filter"), "{rows:#?}");
        assert!(
            rows.iter().any(|r| r.contains("Contact 01 Example")),
            "{rows:#?}"
        );
        assert_eq!(app.areas.switcher_rows[0].1, 1);

        // Filtered query & cursor scrolled down into the list.
        app.switcher = Some(Switcher {
            query: "example".to_owned(),
            cursor: 15,
            offset: 0,
        });
        let terminal = draw(&mut app, 80, 24);
        let rows = text_in(&terminal, app.areas.switcher.unwrap());
        assert!(rows[1].contains("> example"), "{rows:#?}");
        assert!(
            rows.iter().any(|r| r.contains("Contact 16 Example")),
            "{rows:#?}"
        );

        // No matching chats message.
        app.switcher = Some(Switcher {
            query: "nomatch".to_owned(),
            cursor: 0,
            offset: 0,
        });
        let terminal = draw(&mut app, 80, 24);
        let rows = text_in(&terminal, app.areas.switcher.unwrap());
        assert!(
            rows.iter().any(|r| r.contains("no matching chats")),
            "{rows:#?}"
        );

        // Very long query tail-truncates cleanly and renders across tiny terminals without panicking.
        app.switcher = Some(Switcher {
            query: "a_very_long_search_query_with_emoji_👍_and_more_text_here".to_owned(),
            cursor: 0,
            offset: 0,
        });
        for width in 0..=45 {
            for height in 0..=15 {
                draw(&mut app, width, height);
            }
        }
        // Also exercise tiny terminals when matches are non-empty.
        app.switcher = Some(Switcher::default());
        for width in 1..=20 {
            for height in 1..=8 {
                draw(&mut app, width, height);
            }
        }

        // Huge screen dimensions do not overflow switcher_area.
        let huge = switcher_area(Rect::new(0, 0, u16::MAX, u16::MAX));
        assert_eq!((huge.width, huge.height), (60, 16));
    }
}
