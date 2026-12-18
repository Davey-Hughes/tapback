//! One message as the lines the conversation draws, and the measuring of text in terminal cells
//! that the rest of the window shares.

use std::ops::Range;

use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tapback_core::session::{
    AttachmentKind, AttachmentView, Body, DeliveryStatus, MessageView, PreviewState, ReactionCount,
    ReplyView, SendState,
};
use textwrap::WordSeparator;
use textwrap::core::Word;
use textwrap::wrap_algorithms::wrap_first_fit;

/// Dimmed metadata style shared by timestamps, borders, rails, and secondary labels.
pub(crate) const META: Style = Style::new().add_modifier(Modifier::DIM);
/// What tapback says about a message, as against what the message says.
const NOTE: Style = Style::new().add_modifier(Modifier::DIM.union(Modifier::ITALIC));
/// Muted-cyan metadata style so attachment labels stay legible without competing with body text.
const PLACEHOLDER: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::DIM);
/// Distinct reply arrow and quote bar so replies never blend into body text or dim timestamps.
const REPLY_PREFIX: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
const REPLY_QUOTE: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::ITALIC);
const REPLY_UNKNOWN: Style = Style::new()
    .fg(Color::Cyan)
    .add_modifier(Modifier::DIM.union(Modifier::ITALIC));
const URL: Style = Style::new()
    .fg(Color::Cyan)
    .add_modifier(Modifier::UNDERLINED);
const REACTION: Style = Style::new().add_modifier(Modifier::DIM);
const MY_REACTION: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
const PENDING: Style = Style::new().add_modifier(Modifier::DIM);
const NOT_SENT: Style = Style::new().fg(Color::Red);
const MAYBE_SENT: Style = Style::new().fg(Color::Yellow);
const EDITED: &str = "(edited)";
const REPLY_MARKER: &str = "↪ │ ";
const THREAD_FOOTER_MARKER: &str = "↳ ";

const SENDER_COLORS: [Color; 6] = [
    Color::Cyan,
    Color::Green,
    Color::Magenta,
    Color::Yellow,
    Color::Blue,
    Color::LightRed,
];

/// What role a wrapped line plays within a message, so layout can frame content and attach
/// inline photos without recalculating line offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// A reply quote callout line.
    Reply,
    /// An attachment caption line for the attachment at this index on the message.
    Attachment(usize),
    /// Message body text (or an unsent or unsupported notice).
    Body,
    /// Reactions row below the message.
    Reaction,
    /// Outgoing send-state row below the message.
    SendState,
}

/// One wrapped line of a message together with its semantic role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedLine {
    pub line: Line<'static>,
    pub kind: LineKind,
}

/// All wrapped lines for one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedMessage {
    pub lines: Vec<WrappedLine>,
}

/// Deterministic terminal color for a sender name in group chats.
#[must_use]
pub(crate) fn sender_color(sender: &str) -> Color {
    // FNV-1a keeps a sender's color stable across runs without depending on `RandomState`.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sender.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let index = usize::try_from(hash % (SENDER_COLORS.len() as u64)).unwrap_or(0);
    SENDER_COLORS[index]
}

fn styled_line(text: String, style: Style) -> Line<'static> {
    Line::from(Span::styled(text, style))
}

/// The header shown above the first message of a consecutive-sender group, fit to `width` cells:
/// `<sender> · HH:MM` for others in group chats, `HH:MM` for others in 1:1 chats, and `HH:MM · You`
/// for the user's own messages.
#[cfg(test)]
#[must_use]
pub fn header_line(view: &MessageView, width: u16, is_group: bool, time: &str) -> Line<'static> {
    header_line_with(view, width, is_group, time, None)
}

/// Like `header_line`, optionally highlighting search matches within the sender name only (never
/// in the timestamp suffix).
#[must_use]
pub(crate) fn header_line_with(
    view: &MessageView,
    width: u16,
    is_group: bool,
    time: &str,
    highlight: Option<(&str, Style)>,
) -> Line<'static> {
    let width = usize::from(width.max(1));
    if view.from_me {
        return styled_line(cut(&format!("{time} · You"), width), META);
    }
    if is_group && let Some(sender) = view.sender.as_deref() {
        let name = one_line(sender);
        let style = Style::new()
            .fg(sender_color(&name))
            .add_modifier(Modifier::BOLD);
        let suffix = format!(" · {time}");
        let suffix_cells = cells(&suffix);
        if width > suffix_cells + 1 {
            let mut spans = styled_cut(&name, width - suffix_cells, style, highlight);
            spans.push(Span::styled(suffix, META));
            return Line::from(spans);
        }
        let full = format!("{name}{suffix}");
        let ranges = highlight.map_or_default(|(needle, _)| find_matches(&name, needle));
        return Line::from(styled_cut_ranges(
            &full,
            width,
            style,
            &ranges,
            highlight.map(|(_, s)| s),
        ));
    }
    styled_line(cut(time, width), META)
}

/// `view` as structured lines no wider than `width` cells, in this order: what it answers, a
/// caption per attachment, its text (wrapped with highlighted links), its reactions, and its send
/// state or delivery receipt.
#[cfg(test)]
#[must_use]
pub fn wrap_message(view: &MessageView, width: u16) -> WrappedMessage {
    wrap_message_with(
        view,
        width,
        false,
        |_| false,
        None,
        (Timestamp::UNIX_EPOCH, &TimeZone::UTC),
        true,
    )
}

/// Like `wrap_message`, with inline photo captions reflecting preview state and any local decode
/// failure reported by `decode_failed`, plus optional search-match highlighting applied strictly
/// to message content (body text, reply quotes, and attachment names — never UI chrome).
pub(crate) fn wrap_message_with(
    view: &MessageView,
    width: u16,
    inline: bool,
    decode_failed: impl Fn(usize) -> bool,
    highlight: Option<(&str, Style)>,
    clock: (Timestamp, &TimeZone),
    show_reply: bool,
) -> WrappedMessage {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let content_highlight = highlight.filter(|_| matches!(view.body, Body::Text(_)));
    let body =
        match &view.body {
            // Unsending withdraws the whole message, attachments and all.
            Body::Unsent => {
                lines.extend(fill("message unsent", width, NOTE).into_iter().map(|line| {
                    WrappedLine {
                        line,
                        kind: LineKind::Body,
                    }
                }));
                return WrappedMessage { lines };
            }
            Body::Text(text) => text_lines(text, view.edited, width, content_highlight),
            Body::Unsupported => fill("[message tapback can't show]", width, NOTE),
        };
    if show_reply && let Some(reply) = &view.reply {
        lines.push(WrappedLine {
            line: reply_line(reply, width, content_highlight),
            kind: LineKind::Reply,
        });
    }
    lines.extend(
        view.attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| WrappedLine {
                line: caption_line_with(
                    attachment,
                    width,
                    inline,
                    decode_failed(index),
                    content_highlight,
                ),
                kind: LineKind::Attachment(index),
            }),
    );
    lines.extend(body.into_iter().map(|line| WrappedLine {
        line,
        kind: LineKind::Body,
    }));
    lines.extend(
        reaction_lines(&view.reactions, width)
            .into_iter()
            .map(|line| WrappedLine {
                line,
                kind: LineKind::Reaction,
            }),
    );
    if let Some(state) = view.send_state {
        let (label, style) = send_label(state);
        lines.extend(
            fill(label, width, style)
                .into_iter()
                .map(|line| WrappedLine {
                    line,
                    kind: LineKind::SendState,
                }),
        );
    } else if let Some(delivery) = view.delivery {
        let (label, style) = format_delivery(delivery, clock.0, clock.1);
        lines.extend(
            fill(&label, width, style)
                .into_iter()
                .map(|line| WrappedLine {
                    line,
                    kind: LineKind::SendState,
                }),
        );
    }
    WrappedMessage { lines }
}

/// Formats a thread reply-count footer (`↳ 1 reply` or `↳ N replies`), cut to `width` cells.
#[must_use]
pub(crate) fn thread_footer_line(reply_count: u32, width: usize) -> Line<'static> {
    let label = format!(
        "{THREAD_FOOTER_MARKER}{}",
        crate::ui::format_reply_count(reply_count)
    );
    styled_line(cut(&label, width), REPLY_PREFIX)
}

fn reply_line(reply: &ReplyView, width: usize, highlight: Option<(&str, Style)>) -> Line<'static> {
    let marker_cells = cells(REPLY_MARKER);
    match reply {
        ReplyView::Quote(quote) => {
            let quoted = one_line(quote);
            if width <= marker_cells {
                return styled_line(
                    cut(&format!("{REPLY_MARKER}\"{quoted}\""), width),
                    REPLY_PREFIX,
                );
            }
            let room = width - marker_cells;
            let mut spans = vec![Span::styled(REPLY_MARKER, REPLY_PREFIX)];
            if room >= 3 {
                if let Some((needle, hl)) = highlight {
                    spans.push(Span::styled("\"", REPLY_QUOTE));
                    spans.extend(styled_cut(
                        &quoted,
                        room - 2,
                        REPLY_QUOTE,
                        Some((needle, hl)),
                    ));
                    spans.push(Span::styled("\"", REPLY_QUOTE));
                } else {
                    let inner = if cells(&quoted) + 2 <= room {
                        quoted
                    } else {
                        cut(&quoted, room - 2)
                    };
                    spans.push(Span::styled(format!("\"{inner}\""), REPLY_QUOTE));
                }
            } else {
                spans.extend(styled_cut(&quoted, room, REPLY_QUOTE, highlight));
            }
            Line::from(spans)
        }
        ReplyView::Unknown => {
            const UNKNOWN: &str = "replying to earlier message";
            if width <= marker_cells {
                return styled_line(
                    cut(&format!("{REPLY_MARKER}{UNKNOWN}"), width),
                    REPLY_PREFIX,
                );
            }
            Line::from(vec![
                Span::styled(REPLY_MARKER, REPLY_PREFIX),
                Span::styled(cut(UNKNOWN, width - marker_cells), REPLY_UNKNOWN),
            ])
        }
    }
}

fn text_lines(
    text: &str,
    edited: bool,
    width: usize,
    highlight: Option<(&str, Style)>,
) -> Vec<Line<'static>> {
    let text = clean(text);
    // An attachment-only message has empty text, which gets no row of its own.
    let mut lines = if text.trim().is_empty() {
        Vec::new()
    } else {
        fill_body(&text, width, highlight)
    };
    if edited {
        match lines.last_mut() {
            Some(last) if line_cells(last) + 1 + cells(EDITED) <= width => {
                last.push_span(" ");
                last.push_span(Span::styled(EDITED, NOTE));
            }
            _ => lines.extend(fill(EDITED, width, NOTE)),
        }
    }
    lines
}

/// Body text wrapped to `width` cells with `http://` and `https://` URLs and optional search
/// matches highlighted across line breaks.
fn fill_body(text: &str, width: usize, highlight: Option<(&str, Style)>) -> Vec<Line<'static>> {
    text.split('\n')
        .flat_map(|paragraph| wrap_styled_paragraph(paragraph, width, highlight))
        .collect()
}

fn wrap_styled_paragraph(
    paragraph: &str,
    width: usize,
    highlight: Option<(&str, Style)>,
) -> Vec<Line<'static>> {
    let urls = find_url_ranges(paragraph);
    let matches = highlight.map_or_default(|(needle, _)| find_matches(paragraph, needle));
    let hl_style = highlight.map(|(_, style)| style);
    wrap_paragraph_ranges(paragraph, width)
        .into_iter()
        .flat_map(|range| split_range(paragraph, range, width))
        .map(|range| styled_slice(paragraph, range, &urls, &matches, Style::new(), hl_style))
        .collect()
}

/// Finds byte ranges of `http://` and `https://` URLs in `text`, trimming trailing sentence
/// punctuation and unmatched closing delimiters.
fn find_url_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let tail = &text[cursor..];
        let next = match (tail.find("https://"), tail.find("http://")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(rel) = next else {
            break;
        };
        let start = cursor + rel;
        let scheme_len = if text[start..].starts_with("https://") {
            "https://".len()
        } else {
            "http://".len()
        };
        let valid_boundary = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        if !valid_boundary {
            cursor = start + scheme_len;
            continue;
        }
        let raw_end = text[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
            .map_or(text.len(), |offset| start + offset);
        let end = start + trim_url_end(&text[start..raw_end]);
        if end > start + scheme_len {
            ranges.push(start..end);
            cursor = end;
        } else {
            cursor = start + scheme_len;
        }
    }
    ranges
}

fn trim_url_end(candidate: &str) -> usize {
    let mut end = candidate.len();
    while let Some(ch) = candidate[..end].chars().next_back() {
        let strip = match ch {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => unbalanced(&candidate[..end], '(', ')'),
            ']' => unbalanced(&candidate[..end], '[', ']'),
            '}' => unbalanced(&candidate[..end], '{', '}'),
            _ => false,
        };
        if !strip {
            break;
        }
        end -= ch.len_utf8();
    }
    end
}

fn unbalanced(text: &str, open: char, close: char) -> bool {
    let opens = text.chars().filter(|&c| c == open).count();
    let closes = text.chars().filter(|&c| c == close).count();
    closes > opens
}

/// `text` wrapped to `width` cells with a uniform `style`: between words where Unicode allows a
/// line break, and between graphemes in a word wider than the line.
fn fill(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    text.split('\n')
        .flat_map(|paragraph| {
            wrap_paragraph_ranges(paragraph, width)
                .into_iter()
                .flat_map(move |range| split_range(paragraph, range, width))
                .map(move |range| styled_line(paragraph[range].to_owned(), style))
        })
        .collect()
}

/// One paragraph as byte ranges in `paragraph`, each at most `width` cells when words fit, broken
/// only where Unicode allows so a word wider than the line stays whole on its own range.
fn wrap_paragraph_ranges(paragraph: &str, width: usize) -> Vec<Range<usize>> {
    let base = paragraph.as_ptr().addr();
    let end_addr = base + paragraph.len();
    let in_paragraph = |s: &str| -> Option<Range<usize>> {
        if s.is_empty() {
            return None;
        }
        let ptr = s.as_ptr().addr();
        (ptr >= base && ptr + s.len() <= end_addr).then(|| (ptr - base)..(ptr - base + s.len()))
    };
    // textwrap finds the breaks, but it measures each char on its own, which counts an emoji
    // sequence (a family, a skin tone) several times over; the buffer measures it whole.
    let words: Vec<Word> = WordSeparator::UnicodeBreakProperties
        .find_words(paragraph)
        .map(|word| Word {
            width: cells(word.word),
            ..word
        })
        .collect();
    let line_width = f64::from(u32::try_from(width).unwrap_or(u32::MAX));
    wrap_first_fit(&words, &[line_width])
        .into_iter()
        .map(|line| {
            let mut start = None;
            let mut end = 0;
            for (number, word) in line.iter().enumerate() {
                if number > 0
                    && let Some(ws) = in_paragraph(line[number - 1].whitespace)
                {
                    start.get_or_insert(ws.start);
                    end = ws.end;
                }
                if let Some(w) = in_paragraph(word.word) {
                    start.get_or_insert(w.start);
                    end = w.end;
                }
            }
            start.map_or(0..0, |s| s..end)
        })
        .collect()
}

/// `range` of `paragraph` in sub-ranges no wider than `width` cells, broken between graphemes,
/// never inside one as breaking between chars could.
fn split_range(paragraph: &str, range: Range<usize>, width: usize) -> Vec<Range<usize>> {
    let slice = &paragraph[range.clone()];
    if cells(slice) <= width {
        return vec![range];
    }
    let mut pieces = Vec::new();
    let mut piece_start = range.start;
    let mut used = 0;
    for (at, _grapheme, wide) in graphemes(slice) {
        if used > 0 && used + wide > width {
            pieces.push(piece_start..(range.start + at));
            piece_start = range.start + at;
            used = 0;
        }
        used += wide;
    }
    pieces.push(piece_start..range.end);
    pieces
}

fn styled_slice(
    paragraph: &str,
    range: Range<usize>,
    urls: &[Range<usize>],
    matches: &[Range<usize>],
    base: Style,
    highlight: Option<Style>,
) -> Line<'static> {
    if range.is_empty() {
        return styled_line(String::new(), base);
    }
    let mut points = vec![range.start, range.end];
    for url in urls {
        if url.end > range.start && url.start < range.end {
            points.push(url.start.max(range.start));
            points.push(url.end.min(range.end));
        }
    }
    if highlight.is_some() {
        for m in matches {
            if m.end > range.start && m.start < range.end {
                points.push(m.start.max(range.start));
                points.push(m.end.min(range.end));
            }
        }
    }
    points.sort_unstable();
    points.dedup();
    let mut spans = Vec::with_capacity(points.len().saturating_sub(1));
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let in_url = urls.iter().any(|u| u.start <= a && b <= u.end);
        let mut style = if in_url { URL } else { base };
        if let Some(hl) = highlight
            && matches.iter().any(|m| m.start <= a && b <= m.end)
        {
            style = style.patch(hl);
        }
        spans.push(Span::styled(paragraph[a..b].to_owned(), style));
    }
    Line::from(spans)
}

/// Cuts `text` to `width` cells (appending an unhighlighted `"…"` when cut) and applies optional
/// search match highlighting to the retained portion.
fn styled_cut(
    text: &str,
    width: usize,
    base: Style,
    highlight: Option<(&str, Style)>,
) -> Vec<Span<'static>> {
    let Some((needle, hl)) = highlight else {
        return vec![Span::styled(cut(text, width), base)];
    };
    let ranges = find_matches(text, needle);
    styled_cut_ranges(text, width, base, &ranges, Some(hl))
}

fn styled_cut_ranges(
    text: &str,
    width: usize,
    base: Style,
    matches: &[Range<usize>],
    highlight: Option<Style>,
) -> Vec<Span<'static>> {
    let Some(hl) = highlight.filter(|_| !matches.is_empty()) else {
        return vec![Span::styled(cut(text, width), base)];
    };
    if cells(text) <= width {
        return styled_slice(text, 0..text.len(), &[], matches, base, Some(hl)).spans;
    }
    let room = width.saturating_sub(1);
    let mut end = 0;
    let mut used = 0;
    for (at, grapheme, wide) in graphemes(text) {
        if used + wide > room {
            break;
        }
        end = at + grapheme.len();
        used += wide;
    }
    let mut spans = if end > 0 {
        styled_slice(text, 0..end, &[], matches, base, Some(hl)).spans
    } else {
        Vec::new()
    };
    if width > 0 {
        spans.push(Span::styled("…", base));
    }
    spans
}

/// One attachment's caption line at `width` cells. When `inline` is true, photos show their
/// preview status after the size; a name too long for the line is cut before the size and status
/// suffix.
#[cfg(test)]
#[must_use]
pub fn caption_line(
    attachment: &AttachmentView,
    width: usize,
    inline: bool,
    decode_failed: bool,
) -> Line<'static> {
    caption_line_with(attachment, width, inline, decode_failed, None)
}

fn caption_line_with(
    attachment: &AttachmentView,
    width: usize,
    inline: bool,
    decode_failed: bool,
    highlight: Option<(&str, Style)>,
) -> Line<'static> {
    let kind = match attachment.kind {
        AttachmentKind::Missing => {
            return styled_line(cut("[attachment missing]", width), PLACEHOLDER);
        }
        AttachmentKind::Photo => "photo",
        AttachmentKind::File => "file",
    };
    let status = if inline && attachment.kind == AttachmentKind::Photo {
        if decode_failed {
            " · couldn't load"
        } else {
            match attachment.preview {
                PreviewState::None => " · click to load",
                PreviewState::Loading => " · loading…",
                PreviewState::Ready(_) => "",
                PreviewState::Failed(_) => " · couldn't load",
            }
        }
    } else {
        ""
    };
    let name = one_line(&attachment.name);
    let head = format!("[{kind} ");
    let tail = match attachment.bytes {
        Some(bytes) => format!(" · {}{status}]", size(bytes)),
        None => format!("{status}]"),
    };
    let room = width.saturating_sub(cells(&head) + cells(&tail));
    if room == 0 {
        let full = format!("{head}{name}{tail}");
        let shifted: Vec<Range<usize>> = highlight.map_or_default(|(needle, _)| {
            find_matches(&name, needle)
                .into_iter()
                .map(|r| (head.len() + r.start)..(head.len() + r.end))
                .collect()
        });
        return Line::from(styled_cut_ranges(
            &full,
            width,
            PLACEHOLDER,
            &shifted,
            highlight.map(|(_, s)| s),
        ));
    }
    if highlight.is_none() {
        return styled_line(format!("{head}{}{tail}", cut(&name, room)), PLACEHOLDER);
    }
    let mut spans = vec![Span::styled(head, PLACEHOLDER)];
    spans.extend(styled_cut(&name, room, PLACEHOLDER, highlight));
    spans.push(Span::styled(tail, PLACEHOLDER));
    Line::from(spans)
}

/// Reactions as emoji with counts when greater than 1, two spaces apart, a reaction never split
/// across lines.
fn reaction_lines(reactions: &[ReactionCount], width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut line = Line::default();
    let mut used = 0;
    for reaction in reactions {
        let label = if reaction.count == 1 {
            emoji(&reaction.kind)
        } else {
            format!("{} {}", emoji(&reaction.kind), reaction.count)
        };
        let shown = cut(&label, width);
        let wide = cells(&shown);
        if used > 0 && used + 2 + wide > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            line.push_span(Span::styled("  ", REACTION));
            used += 2;
        }
        let style = if reaction.mine { MY_REACTION } else { REACTION };
        line.push_span(Span::styled(shown, style));
        used += wide;
    }
    if used > 0 {
        lines.push(line);
    }
    lines
}

/// The emoji for a standard tapback; a custom reaction's kind is already its emoji.
fn emoji(kind: &str) -> String {
    match kind {
        "love" => "❤",
        "like" => "👍",
        "dislike" => "👎",
        "laugh" => "😂",
        "emphasis" => "‼",
        "question" => "❓",
        custom => return one_line(custom),
    }
    .to_owned()
}

fn send_label(state: SendState) -> (&'static str, Style) {
    match state {
        SendState::Uploading => ("uploading…", PENDING),
        SendState::Sending => ("sending…", PENDING),
        SendState::Sent => ("sent", PENDING),
        SendState::NotSent => ("not sent", NOT_SENT),
        SendState::MaybeSent => ("may not have sent — check your phone", MAYBE_SENT),
    }
}

/// Formats a delivery or read receipt in the app's local timezone for display below the latest
/// outgoing message.
pub(crate) fn format_delivery(
    status: DeliveryStatus,
    now: Timestamp,
    tz: &TimeZone,
) -> (String, Style) {
    match status {
        DeliveryStatus::Delivered { .. } => ("Delivered".to_owned(), META),
        DeliveryStatus::Read { at: None } => ("Read".to_owned(), META),
        DeliveryStatus::Read { at: Some(ts) } => {
            let today = tz.to_datetime(now).date();
            let read_dt = tz.to_datetime(ts);
            let read_day = read_dt.date();
            let label = if read_day == today {
                format!("Read {}", read_dt.strftime("%H:%M"))
            } else if read_day == today.saturating_sub(1.days()) {
                "Read Yesterday".to_owned()
            } else {
                format!("Read {}", read_dt.strftime("%b %-d"))
            };
            (label, META)
        }
        DeliveryStatus::SentAsSms => ("Sent as SMS".to_owned(), META),
        DeliveryStatus::Failed => ("Not delivered".to_owned(), NOT_SENT),
    }
}

/// A size in decimal units, as the Mac's Finder shows it: bytes under a thousand, whole
/// kilobytes, and megabytes or gigabytes to one decimal.
pub(crate) fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..999_500 => format!("{} KB", (bytes + 500) / 1_000),
        999_500..999_950_000 => tenths(bytes, 100_000, "MB"),
        _ => tenths(bytes, 100_000_000, "GB"),
    }
}

/// `bytes` in a unit ten `tenth`s wide, rounded to one decimal.
fn tenths(bytes: u64, tenth: u64, unit: &str) -> String {
    let count = bytes.saturating_add(tenth / 2) / tenth;
    format!("{}.{} {unit}", count / 10, count % 10)
}

/// Each grapheme of `text` that the buffer draws, with its byte offset in `text` and the cells it
/// takes, measured as the buffer measures them. Graphemes holding a control character are left
/// out, as the buffer leaves them out.
pub(crate) fn graphemes(text: &str) -> Vec<(usize, &str, usize)> {
    let span = Span::raw(text);
    let start = text.as_ptr().addr();
    // The span borrows `text`, so each grapheme's address gives its offset in it.
    let found: Vec<(usize, usize, usize)> = span
        .styled_graphemes(Style::new())
        .map(|grapheme| {
            let symbol = grapheme.symbol;
            let wide = usize::from(symbol.cell_width());
            (symbol.as_ptr().addr() - start, symbol.len(), wide)
        })
        .collect();
    found
        .into_iter()
        .map(|(at, len, wide)| (at, &text[at..at + len], wide))
        .collect()
}

/// The cells `text` takes on screen.
pub(crate) fn cells(text: &str) -> usize {
    graphemes(text).iter().map(|(_, _, wide)| wide).sum()
}

/// The cells `line` takes on screen.
pub(crate) fn line_cells(line: &Line) -> usize {
    line.spans.iter().map(|span| cells(&span.content)).sum()
}

/// `text` cut to `width` cells, ending in "…" when it was cut.
pub(crate) fn cut(text: &str, width: usize) -> String {
    if cells(text) <= width {
        return text.to_owned();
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
    if width > 0 {
        shown.push('…');
    }
    shown
}

/// `text` for one row: a line break, a tab or any other control character becomes a space. The
/// buffer drops control characters, which would run the words either side together.
pub(crate) fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// `text` with its line breaks kept and every other control character turned into a space.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect()
}

/// Non-overlapping case-insensitive byte ranges of `needle` inside `haystack`.
/// Maps folded positions back to original char boundaries so length-changing Unicode case
/// mappings (such as `İ`) never split a UTF-8 code point.
pub(crate) fn find_matches(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    // Fold char-by-char to match haystack folding (e.g. Greek capital sigma at word end).
    let needle_lower: String = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_lower.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let mut folded = String::with_capacity(haystack.len());
    let mut map: Vec<(usize, usize)> = Vec::with_capacity(haystack.len());
    for (orig_start, ch) in haystack.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lower in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            let encoded = lower.encode_utf8(&mut buf);
            folded.push_str(encoded);
            for _ in 0..encoded.len() {
                map.push((orig_start, orig_end));
            }
        }
    }
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut pos = 0;
    while let Some(rel) = folded[pos..].find(&needle_lower) {
        let f_start = pos + rel;
        let f_end = f_start + needle_lower.len();
        let orig_start = map[f_start].0;
        let orig_end = map[f_end - 1].1;
        if ranges.last().is_none_or(|prev| prev.end <= orig_start) {
            ranges.push(orig_start..orig_end);
        }
        pos = f_end;
    }
    ranges
}

/// Applies `highlight` to every case-insensitive occurrence of `needle` across `line`'s
/// concatenated text, preserving each span's existing style and line alignment.
pub(crate) fn highlight_line(line: Line<'static>, needle: &str, highlight: Style) -> Line<'static> {
    if needle.is_empty() || line.spans.is_empty() {
        return line;
    }
    let alignment = line.alignment;
    let line_style = line.style;
    let full: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let matches = find_matches(&full, needle);
    if matches.is_empty() {
        return line;
    }
    let mut spans = Vec::with_capacity(line.spans.len());
    let mut span_start = 0;
    for span in line.spans {
        let content = span.content.as_ref();
        let span_end = span_start + content.len();
        let mut cursor = span_start;
        for m in &matches {
            if m.end <= cursor {
                continue;
            }
            if m.start >= span_end {
                break;
            }
            let seg_start = m.start.max(cursor);
            let seg_end = m.end.min(span_end);
            if seg_start > cursor {
                spans.push(Span::styled(
                    content[(cursor - span_start)..(seg_start - span_start)].to_owned(),
                    span.style,
                ));
            }
            if seg_end > seg_start {
                spans.push(Span::styled(
                    content[(seg_start - span_start)..(seg_end - span_start)].to_owned(),
                    span.style.patch(highlight),
                ));
            }
            cursor = seg_end;
        }
        if cursor < span_end {
            spans.push(Span::styled(
                content[(cursor - span_start)..].to_owned(),
                span.style,
            ));
        }
        span_start = span_end;
    }
    let mut out = Line::from(spans).style(line_style);
    out.alignment = alignment;
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use jiff::Timestamp;
    use jiff::tz::TimeZone;
    use ratatui::style::{Color, Modifier};
    use ratatui::text::Line;
    use tapback_core::session::{
        AttachmentKind, AttachmentView, Body, DeliveryStatus, PreviewState, ReactionCount,
        ReplyView, SendState,
    };

    use super::{
        LineKind, META, MY_REACTION, NOTE, PLACEHOLDER, REACTION, REPLY_PREFIX, REPLY_QUOTE,
        REPLY_UNKNOWN, URL, WrappedMessage, caption_line, cells, cut, header_line, line_cells,
        sender_color, size, wrap_message,
    };
    use crate::test_support::{message, mine};

    fn line_text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn text(wrapped: &WrappedMessage) -> Vec<String> {
        wrapped.lines.iter().map(|l| line_text(&l.line)).collect()
    }

    fn kinds(wrapped: &WrappedMessage) -> Vec<LineKind> {
        wrapped.lines.iter().map(|l| l.kind).collect()
    }

    fn attachment(kind: AttachmentKind, name: &str, bytes: Option<u64>) -> AttachmentView {
        AttachmentView {
            kind,
            name: name.to_owned(),
            bytes,
            preview: PreviewState::None,
        }
    }

    #[test]
    fn wraps_wide_and_long_text() {
        let word = "w".repeat(2_000);
        let input = format!("👩‍👩‍👧‍👦 漢字かな {word} 漢字かな👩‍👩‍👧‍👦");
        let wrapped = wrap_message(&message(1, &input), 30);
        for item in &wrapped.lines {
            assert!(line_cells(&item.line) <= 30, "{item:?}");
            assert!(item.line.width() <= 30, "{item:?}");
        }
        let drawn: String = text(&wrapped)
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let sent: String = input.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(drawn, sent);
        assert!(
            wrapped.lines.len() > 2_000 / 30,
            "{} lines",
            wrapped.lines.len()
        );
    }

    #[test]
    fn a_family_emoji_is_never_split() {
        let family = "👩‍👩‍👧‍👦";
        let lines = text(&wrap_message(&message(1, &family.repeat(20)), 10));
        assert_eq!(lines.len(), 4, "{lines:?}");
        for line in &lines {
            assert_eq!(
                line.matches(family).count() * family.len(),
                line.len(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn cut_fits_by_cells() {
        assert_eq!(cut("hello", 5), "hello");
        assert_eq!(cut("hello", 4), "hel…");
        assert_eq!(cut("漢字かな", 5), "漢字…");
        assert_eq!(cut("hello", 0), "");
        assert_eq!(cells("漢字 ok"), 7);
    }

    #[test]
    fn sizes_use_decimal_units() {
        for (bytes, shown) in [
            (0, "0 B"),
            (999, "999 B"),
            (1_000, "1 KB"),
            (120_000, "120 KB"),
            (999_499, "999 KB"),
            (999_500, "1.0 MB"),
            (2_149_999, "2.1 MB"),
            (999_949_999, "999.9 MB"),
            (999_950_000, "1.0 GB"),
            (1_500_000_000, "1.5 GB"),
            (u64::MAX, "18446744073.7 GB"),
        ] {
            assert_eq!(size(bytes), shown, "{bytes}");
        }
    }

    #[test]
    fn placeholders_name_the_kind_and_size_and_use_muted_metadata_style() {
        let mut view = message(1, "");
        view.attachments = vec![
            attachment(AttachmentKind::Photo, "IMG_0001.HEIC", Some(2_100_000)),
            attachment(AttachmentKind::File, "notes.pdf", Some(120_000)),
            attachment(AttachmentKind::Missing, "gone.png", Some(5)),
            attachment(AttachmentKind::Photo, "unsized.jpg", None),
        ];
        let wrapped = wrap_message(&view, 40);
        assert_eq!(
            text(&wrapped),
            [
                "[photo IMG_0001.HEIC · 2.1 MB]",
                "[file notes.pdf · 120 KB]",
                "[attachment missing]",
                "[photo unsized.jpg]",
            ]
        );
        assert_eq!(
            kinds(&wrapped),
            [
                LineKind::Attachment(0),
                LineKind::Attachment(1),
                LineKind::Attachment(2),
                LineKind::Attachment(3),
            ]
        );
        for item in &wrapped.lines {
            assert_eq!(item.line.spans[0].style, PLACEHOLDER);
        }
    }

    #[test]
    fn a_long_attachment_name_is_cut_and_keeps_its_size() {
        let mut view = message(1, "");
        let name = format!("{}.jpg", "a".repeat(40));
        view.attachments = vec![attachment(AttachmentKind::Photo, &name, Some(2_100_000))];
        assert_eq!(text(&wrap_message(&view, 24)), ["[photo aaaaaa… · 2.1 MB]"]);
        assert_eq!(text(&wrap_message(&view, 12)), ["[photo aaaa…"]);
    }

    #[test]
    fn unsent_and_unsupported_say_so() {
        let mut view = message(1, "withdrawn words");
        view.body = Body::Unsent;
        view.reply = Some(ReplyView::Unknown);
        view.attachments = vec![attachment(AttachmentKind::Photo, "a.jpg", None)];
        let wrapped = wrap_message(&view, 40);
        assert_eq!(text(&wrapped), ["message unsent"]);
        assert_eq!(kinds(&wrapped), [LineKind::Body]);
        assert_eq!(wrapped.lines[0].line.spans[0].style, NOTE);

        view.body = Body::Unsupported;
        view.reply = None;
        view.attachments.clear();
        let wrapped = wrap_message(&view, 40);
        assert_eq!(text(&wrapped), ["[message tapback can't show]"]);
        assert_eq!(kinds(&wrapped), [LineKind::Body]);
    }

    #[test]
    fn edited_follows_the_text_in_dim_italic() {
        let mut view = message(1, "fixed typo");
        view.edited = true;
        let wrapped = wrap_message(&view, 40);
        assert_eq!(text(&wrapped), ["fixed typo (edited)"]);
        assert_eq!(wrapped.lines[0].line.spans.last().unwrap().style, NOTE);
        assert_eq!(text(&wrap_message(&view, 12)), ["fixed typo", "(edited)"]);

        view.body = Body::Text(String::new());
        view.attachments = vec![attachment(AttachmentKind::Photo, "a.jpg", None)];
        let wrapped = wrap_message(&view, 40);
        assert_eq!(text(&wrapped), ["[photo a.jpg]", "(edited)"]);
        assert_eq!(kinds(&wrapped), [LineKind::Attachment(0), LineKind::Body]);
    }

    #[test]
    fn reactions_are_dim_by_default_and_bold_accent_when_mine() {
        let mut view = message(1, "hi");
        view.reactions = [
            "love", "like", "dislike", "laugh", "emphasis", "question", "🎉",
        ]
        .into_iter()
        .zip(1..)
        .map(|(kind, count)| ReactionCount {
            kind: kind.to_owned(),
            count,
            mine: kind == "like",
        })
        .collect();
        let wrapped = wrap_message(&view, 80);
        assert_eq!(
            text(&wrapped),
            ["hi", "❤  👍 2  👎 3  😂 4  ‼ 5  ❓ 6  🎉 7"]
        );
        assert_eq!(kinds(&wrapped), [LineKind::Body, LineKind::Reaction]);
        for span in &wrapped.lines[1].line.spans {
            if span.content.starts_with('👍') {
                assert_eq!(span.style, MY_REACTION, "{span:?}");
            } else {
                assert_eq!(span.style, REACTION, "{span:?}");
            }
        }
        assert_eq!(
            text(&wrap_message(&view, 12)),
            ["hi", "❤  👍 2", "👎 3  😂 4", "‼ 5  ❓ 6", "🎉 7"]
        );
    }

    #[test]
    fn replies_have_distinct_callout_for_quote_and_unknown() {
        let mut view = message(1, "agreed");
        view.reply = Some(ReplyView::Quote("see you\nat noon".to_owned()));
        let wrapped = wrap_message(&view, 40);
        assert_eq!(text(&wrapped), ["↪ │ \"see you at noon\"", "agreed"]);
        assert_eq!(kinds(&wrapped), [LineKind::Reply, LineKind::Body]);
        assert_eq!(wrapped.lines[0].line.spans[0].style, REPLY_PREFIX);
        assert_eq!(wrapped.lines[0].line.spans[1].style, REPLY_QUOTE);

        // Narrow widths keep the reply marker and balanced quotes when room allows.
        assert_eq!(text(&wrap_message(&view, 14))[0], "↪ │ \"see you…\"");
        assert_eq!(text(&wrap_message(&view, 6))[0], "↪ │ s…");
        assert!(line_cells(&wrap_message(&view, 3).lines[0].line) <= 3);

        view.reply = Some(ReplyView::Unknown);
        let wrapped = wrap_message(&view, 40);
        assert_eq!(
            text(&wrapped),
            ["↪ │ replying to earlier message", "agreed"]
        );
        assert_eq!(wrapped.lines[0].line.spans[0].style, REPLY_PREFIX);
        assert_eq!(wrapped.lines[0].line.spans[1].style, REPLY_UNKNOWN);
        assert_eq!(text(&wrap_message(&view, 12))[0], "↪ │ replyin…");
        assert!(line_cells(&wrap_message(&view, 3).lines[0].line) <= 3);
    }

    #[test]
    fn headers_show_time_and_colored_sender_for_groups() {
        let theirs = message(1, "hello");
        let group_hdr = header_line(&theirs, 40, true, "14:00");
        assert_eq!(line_text(&group_hdr), "Avery Example · 14:00");
        assert_eq!(
            group_hdr.spans[0].style.fg,
            Some(sender_color("Avery Example"))
        );
        assert!(
            group_hdr.spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(group_hdr.spans[1].style, META);

        // Long sender names truncate before the timestamp.
        let tight = header_line(&theirs, 14, true, "14:00");
        assert_eq!(line_text(&tight), "Avery… · 14:00");
        assert!(line_cells(&header_line(&theirs, 6, true, "14:00")) <= 6);

        // 1:1 incoming shows dimmed HH:MM only.
        let dm_hdr = header_line(&theirs, 40, false, "14:00");
        assert_eq!(line_text(&dm_hdr), "14:00");
        assert_eq!(dm_hdr.spans[0].style, META);

        // Outgoing shows dimmed HH:MM · You.
        let own_hdr = header_line(&mine(2, "hi"), 40, true, "14:05");
        assert_eq!(line_text(&own_hdr), "14:05 · You");
        assert_eq!(own_hdr.spans[0].style, META);

        // Sender colors are deterministic across calls and span multiple palette slots.
        assert_eq!(sender_color("Avery Example"), sender_color("Avery Example"));
        let distinct: std::collections::HashSet<Color> = [
            "Avery Example",
            "Blake Example",
            "Casey Example",
            "Devon Example",
            "Ellis Example",
            "Finley Example",
            "Gray Example",
            "Harper Example",
        ]
        .into_iter()
        .map(sender_color)
        .collect();
        assert!(distinct.len() >= 3, "{distinct:?}");
    }

    #[test]
    fn wrapped_lines_carry_attachment_indices_without_offset_math() {
        let mut view = message(1, "caption");
        view.reply = Some(ReplyView::Unknown);
        view.attachments = vec![
            attachment(AttachmentKind::Photo, "a.jpg", None),
            attachment(AttachmentKind::File, "b.pdf", None),
        ];
        let wrapped = wrap_message(&view, 40);
        let attachments: Vec<(usize, String)> = wrapped
            .lines
            .iter()
            .filter_map(|item| match item.kind {
                LineKind::Attachment(idx) => Some((idx, line_text(&item.line))),
                _ => None,
            })
            .collect();
        assert_eq!(
            attachments,
            [
                (0, "[photo a.jpg]".to_owned()),
                (1, "[file b.pdf]".to_owned()),
            ]
        );
    }

    #[test]
    fn send_states_are_tagged_and_styled() {
        for (state, label, expected_fg, dim) in [
            (SendState::Uploading, "uploading…", None, true),
            (SendState::Sending, "sending…", None, true),
            (SendState::Sent, "sent", None, true),
            (SendState::NotSent, "not sent", Some(Color::Red), false),
            (
                SendState::MaybeSent,
                "may not have sent — check your phone",
                Some(Color::Yellow),
                false,
            ),
        ] {
            let mut view = mine(1, "on my way");
            view.send_state = Some(state);
            let wrapped = wrap_message(&view, 40);
            assert_eq!(text(&wrapped), ["on my way", label]);
            assert_eq!(kinds(&wrapped), [LineKind::Body, LineKind::SendState]);
            let style = wrapped.lines[1].line.spans[0].style;
            assert_eq!(style.fg, expected_fg, "{state:?}");
            assert_eq!(style.add_modifier.contains(Modifier::DIM), dim, "{state:?}");
        }
        let mut view = mine(1, "ok");
        view.send_state = Some(SendState::MaybeSent);
        assert_eq!(
            text(&wrap_message(&view, 20)),
            ["ok", "may not have sent —", "check your phone"]
        );
    }

    #[test]
    fn highlights_urls_and_strips_trailing_punctuation() {
        let view = message(
            1,
            "See (https://example.com/docs/Rust_(lang)), [https://example.com/b], {https://example.com/c}, https://example.com/d_[1], https://example.com/e_{2}, http://example.org/a! and foohttps://no.example",
        );
        let wrapped = wrap_message(&view, 240);
        assert_eq!(wrapped.lines.len(), 1);
        let url_spans: Vec<&str> = wrapped.lines[0]
            .line
            .spans
            .iter()
            .filter(|s| s.style == URL)
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(
            url_spans,
            [
                "https://example.com/docs/Rust_(lang)",
                "https://example.com/b",
                "https://example.com/c",
                "https://example.com/d_[1]",
                "https://example.com/e_{2}",
                "http://example.org/a",
            ]
        );
        // Plain text stays default (not dimmed, not underlined).
        assert_eq!(
            wrapped.lines[0].line.spans[0].style,
            ratatui::style::Style::new()
        );

        // Bare schemes without a host are not highlighted.
        let bare = wrap_message(&message(2, "type https:// or http://."), 40);
        assert!(bare.lines[0].line.spans.iter().all(|s| s.style != URL));
    }

    #[test]
    fn preserves_url_highlighting_across_wrapped_lines() {
        // Long URL without slashes forces grapheme hard-splitting across multiple lines.
        let long_url = "https://example.com/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let wrapped = wrap_message(&message(1, &format!("link: {long_url}.")), 20);
        assert!(wrapped.lines.len() >= 3, "{:?}", text(&wrapped));
        let highlighted: String = wrapped
            .lines
            .iter()
            .flat_map(|item| item.line.spans.iter())
            .filter(|span| span.style == URL)
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(highlighted, long_url);
        let plain: String = wrapped
            .lines
            .iter()
            .flat_map(|item| item.line.spans.iter())
            .filter(|span| span.style != URL)
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(plain, "link: .");

        // Slash-separated URL wrapped by Unicode word-break keeps URL style on every line.
        let slash_url = "https://example.com/one/two/three/four";
        let wrapped = wrap_message(&message(2, &format!("Go {slash_url}, ok")), 22);
        assert!(wrapped.lines.len() >= 2, "{:?}", text(&wrapped));
        let highlighted: String = wrapped
            .lines
            .iter()
            .flat_map(|item| item.line.spans.iter())
            .filter(|span| span.style == URL)
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(highlighted, slash_url);
    }

    #[test]
    fn control_characters_become_spaces() {
        let mut view = message(1, "tab\there\r\nnext\u{1b}[1m");
        view.sender = Some("Avery\nExample".to_owned());
        assert_eq!(text(&wrap_message(&view, 40)), ["tab here", "next [1m"]);
        assert_eq!(
            line_text(&header_line(&view, 40, true, "14:00")),
            "Avery Example · 14:00"
        );
    }

    #[test]
    fn captions_reflect_inline_preview_states() {
        let mut photo = attachment(AttachmentKind::Photo, "IMG_0001.HEIC", Some(2_100_000));
        let caption_text = |att: &AttachmentView, width, inline, decode_failed| {
            line_text(&caption_line(att, width, inline, decode_failed))
        };

        assert_eq!(
            caption_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB · click to load]"
        );

        photo.preview = PreviewState::Loading;
        assert_eq!(
            caption_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB · loading…]"
        );

        photo.preview = PreviewState::Ready(PathBuf::from("/tmp/p.jpg"));
        assert_eq!(
            caption_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB]"
        );
        assert_eq!(
            caption_text(&photo, 60, true, true),
            "[photo IMG_0001.HEIC · 2.1 MB · couldn't load]"
        );

        photo.preview = PreviewState::Failed("sips failed".to_owned());
        assert_eq!(
            caption_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB · couldn't load]"
        );

        let mut no_size = attachment(AttachmentKind::Photo, "pic.jpg", None);
        assert_eq!(
            caption_text(&no_size, 40, true, false),
            "[photo pic.jpg · click to load]"
        );
        no_size.preview = PreviewState::Loading;
        assert_eq!(
            caption_text(&no_size, 40, true, false),
            "[photo pic.jpg · loading…]"
        );
        no_size.preview = PreviewState::Ready(PathBuf::from("/tmp/u.jpg"));
        assert_eq!(caption_text(&no_size, 40, true, false), "[photo pic.jpg]");
        assert_eq!(
            caption_text(&no_size, 40, true, true),
            "[photo pic.jpg · couldn't load]"
        );

        let mut long = attachment(
            AttachmentKind::Photo,
            &format!("{}.jpg", "a".repeat(40)),
            Some(2_100_000),
        );
        assert_eq!(
            caption_text(&long, 38, true, false),
            "[photo aaaa… · 2.1 MB · click to load]"
        );
        long.preview = PreviewState::Loading;
        assert_eq!(
            caption_text(&long, 34, true, false),
            "[photo aaaaa… · 2.1 MB · loading…]"
        );
        long.preview = PreviewState::Failed("err".to_owned());
        assert_eq!(
            caption_text(&long, 40, true, false),
            "[photo aaaaaa… · 2.1 MB · couldn't load]"
        );

        for preview in [
            PreviewState::None,
            PreviewState::Loading,
            PreviewState::Ready(PathBuf::from("/tmp/p.jpg")),
            PreviewState::Failed("err".to_owned()),
        ] {
            photo.preview = preview;
            assert_eq!(
                caption_text(&photo, 60, false, false),
                "[photo IMG_0001.HEIC · 2.1 MB]"
            );
            assert_eq!(
                caption_text(&photo, 60, false, true),
                "[photo IMG_0001.HEIC · 2.1 MB]"
            );
        }
        let file = attachment(AttachmentKind::File, "notes.pdf", Some(120_000));
        assert_eq!(
            caption_text(&file, 60, true, true),
            "[file notes.pdf · 120 KB]"
        );
        let missing = attachment(AttachmentKind::Missing, "gone.png", Some(5));
        assert_eq!(
            caption_text(&missing, 60, true, true),
            "[attachment missing]"
        );
    }

    #[test]
    fn find_matches_and_highlight_line_handle_case_and_unicode() {
        use super::{find_matches, highlight_line};
        use ratatui::layout::Alignment;
        use ratatui::style::{Color, Style};
        use ratatui::text::Span;

        assert_eq!(find_matches("hello", ""), []);
        assert_eq!(find_matches("", "a"), []);
        assert_eq!(
            find_matches("Hello HELLO hello", "hello"),
            [0..5, 6..11, 12..17]
        );

        // Turkish capital dotted I expands in lowercase; match ranges must stay on char boundaries.
        let turkish = "İstanbul city";
        let ranges = find_matches(turkish, "city");
        assert_eq!(ranges.len(), 1);
        assert_eq!(&turkish[ranges[0].clone()], "city");

        // Greek capital sigma at word end folds identically in haystack and needle.
        let full = 0.."ΛΟΓΟΣ".len();
        assert_eq!(find_matches("ΛΟΓΟΣ", "ΛΟΓΟΣ"), std::slice::from_ref(&full));
        assert_eq!(find_matches("ΛΟΓΟΣ", "λογοσ"), std::slice::from_ref(&full));

        let hi = Style::new().bg(Color::Yellow).fg(Color::Black);
        let line = Line::from(vec![
            Span::raw("Meet for "),
            Span::styled("Dinner", Style::new().fg(Color::Cyan)),
            Span::raw(" tonight"),
        ])
        .right_aligned();
        let highlighted = highlight_line(line, "dinner", hi);
        assert_eq!(highlighted.alignment, Some(Alignment::Right));
        assert_eq!(highlighted.to_string(), "Meet for Dinner tonight");
        assert_eq!(highlighted.spans[1].content, "Dinner");
        assert_eq!(highlighted.spans[1].style.bg, Some(Color::Yellow));
        assert_eq!(highlighted.spans[1].style.fg, Some(Color::Black));
        assert_eq!(highlighted.spans[0].style.bg, None);

        // Cross-span match preserves each span's underlying style while patching highlight.
        let cross = Line::from(vec![
            Span::raw("visit "),
            Span::styled("https://example.com", URL),
            Span::raw(" today"),
        ]);
        let cross_hi = highlight_line(cross, "visit https", hi);
        let highlighted_text: String = cross_hi
            .spans
            .iter()
            .filter(|s| s.style.bg == Some(Color::Yellow))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(highlighted_text, "visit https");
        let url_part = cross_hi
            .spans
            .iter()
            .find(|s| s.content == "https")
            .unwrap();
        assert!(url_part.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn wrap_message_highlight_handles_wrapped_cross_url_and_skips_chrome() {
        use super::{header_line_with, wrap_message_with};
        use ratatui::style::Style;

        let hi = Style::new().bg(Color::Yellow).fg(Color::Black);
        let highlighted_text = |line: &Line<'_>| -> String {
            line.spans
                .iter()
                .filter(|s| s.style.bg == Some(Color::Yellow))
                .map(|s| s.content.as_ref())
                .collect()
        };

        // Wrapped match across line break and across URL boundary.
        let clock = (Timestamp::UNIX_EPOCH, &TimeZone::UTC);
        let wrap = |m, w, inline, needle| {
            wrap_message_with(m, w, inline, |_| false, Some((needle, hi)), clock, true)
        };
        let mut msg = message(1, "visit https://example.com today");
        msg.edited = true;
        let wrapped_wide = wrap(&msg, 40, false, "visit https");
        assert_eq!(highlighted_text(&wrapped_wide.lines[0].line), "visit https");
        let wrapped = wrap(&msg, 12, false, "visit https");
        assert_eq!(highlighted_text(&wrapped.lines[0].line), "visit");
        assert_eq!(highlighted_text(&wrapped.lines[1].line), "https");

        // Multi-word wrapped match highlights both lines even across the wrap break.
        let msg2 = message(2, "dinner at seven");
        let wrapped2 = wrap(&msg2, 10, false, "at seven");
        assert_eq!(text(&wrapped2), ["dinner at", "seven"]);
        assert_eq!(highlighted_text(&wrapped2.lines[0].line), "at");
        assert_eq!(highlighted_text(&wrapped2.lines[1].line), "seven");

        // UI chrome is never highlighted: "(edited)", reply marker/unknown, attachment chrome.
        let mut chrome = message(3, "plain body");
        chrome.edited = true;
        chrome.reply = Some(ReplyView::Unknown);
        chrome.attachments = vec![
            attachment(AttachmentKind::Photo, "sunset.jpg", Some(2_100_000)),
            attachment(AttachmentKind::Missing, "gone.png", None),
        ];
        for chrome_needle in [
            "edited",
            "replying",
            "earlier",
            "↪",
            "photo",
            "MB",
            "click",
            "load",
            "missing",
            "attachment",
        ] {
            let w = wrap(&chrome, 50, true, chrome_needle);
            for line in &w.lines {
                assert_eq!(
                    highlighted_text(&line.line),
                    "",
                    "chrome {chrome_needle:?} falsely highlighted in {:?}",
                    line.line
                );
            }
        }

        // Attachment name itself IS highlighted without highlighting surrounding chrome.
        let w = wrap(&chrome, 50, true, "sunset");
        assert_eq!(highlighted_text(&w.lines[1].line), "sunset");
        // Narrow attachment caption still highlights only the name, never "[photo ".
        let w_narrow = wrap(&chrome, 10, true, "photo");
        assert_eq!(highlighted_text(&w_narrow.lines[1].line), "");

        // Quote text is highlighted, but enclosing quotes and prefix are not.
        let mut quoted = message(4, "ok");
        quoted.reply = Some(ReplyView::Quote("meet at noon".to_owned()));
        let wq = wrap(&quoted, 40, false, "\"");
        assert_eq!(highlighted_text(&wq.lines[0].line), "");
        let wq2 = wrap(&quoted, 40, false, "noon");
        assert_eq!(highlighted_text(&wq2.lines[0].line), "noon");

        // Header highlights sender name, never the timestamp suffix, even when narrow.
        let mut group_msg = message(5, "hi");
        group_msg.sender = Some("Alex".to_owned());
        let hdr = header_line_with(&group_msg, 20, true, "12:00", Some(("12:00", hi)));
        assert_eq!(highlighted_text(&hdr), "");
        let hdr_narrow = header_line_with(&group_msg, 6, true, "12:00", Some(("12", hi)));
        assert_eq!(highlighted_text(&hdr_narrow), "");
        let hdr_hit = header_line_with(&group_msg, 20, true, "12:00", Some(("alex", hi)));
        assert_eq!(highlighted_text(&hdr_hit), "Alex");
    }

    #[test]
    fn delivery_status_formats_delivered_read_today_yesterday_older_sms_and_failed() {
        use super::{NOT_SENT, format_delivery};
        use jiff::tz::offset;

        let tz = TimeZone::fixed(offset(-5));
        // 2026-12-12 01:30 local (-05:00) == 2026-12-12T06:30:00Z
        let now: Timestamp = "2026-12-12T06:30:00Z".parse().unwrap();
        // Same local day (2026-12-12 00:45 -05:00 == 2026-12-12T05:45:00Z)
        let read_today: Timestamp = "2026-12-12T05:45:00Z".parse().unwrap();
        // Previous local day even though same UTC date! (2026-12-11 23:15 -05:00 == 2026-12-12T04:15:00Z)
        let read_yesterday: Timestamp = "2026-12-12T04:15:00Z".parse().unwrap();
        // Earlier date (2026-12-08 14:00 -05:00 == 2026-12-08T19:00:00Z)
        let read_older: Timestamp = "2026-12-08T19:00:00Z".parse().unwrap();

        assert_eq!(
            format_delivery(
                DeliveryStatus::Delivered {
                    at: Some(read_today)
                },
                now,
                &tz
            ),
            ("Delivered".to_owned(), META)
        );
        assert_eq!(
            format_delivery(
                DeliveryStatus::Read {
                    at: Some(read_today)
                },
                now,
                &tz
            ),
            ("Read 00:45".to_owned(), META)
        );
        assert_eq!(
            format_delivery(
                DeliveryStatus::Read {
                    at: Some(read_yesterday)
                },
                now,
                &tz
            ),
            ("Read Yesterday".to_owned(), META)
        );
        assert_eq!(
            format_delivery(
                DeliveryStatus::Read {
                    at: Some(read_older)
                },
                now,
                &tz
            ),
            ("Read Dec 8".to_owned(), META)
        );
        assert_eq!(
            format_delivery(DeliveryStatus::Read { at: None }, now, &tz),
            ("Read".to_owned(), META)
        );
        assert_eq!(
            format_delivery(DeliveryStatus::SentAsSms, now, &tz),
            ("Sent as SMS".to_owned(), META)
        );
        assert_eq!(
            format_delivery(DeliveryStatus::Failed, now, &tz),
            ("Not delivered".to_owned(), NOT_SENT)
        );
    }

    #[test]
    fn send_state_takes_precedence_over_delivery_status() {
        let mut view = mine(1, "hello");
        view.send_state = Some(SendState::Sending);
        view.delivery = Some(DeliveryStatus::Delivered { at: None });
        let wrapped = wrap_message(&view, 40);
        let state_lines: Vec<String> = wrapped
            .lines
            .iter()
            .filter(|l| l.kind == LineKind::SendState)
            .map(|l| l.line.to_string())
            .collect();
        assert_eq!(state_lines, ["sending…"]);
    }

    #[test]
    fn delivery_status_wraps_safely_at_width_1() {
        use super::wrap_message_with;

        let now: Timestamp = "2026-12-12T12:00:00Z".parse().unwrap();
        let tz = TimeZone::UTC;
        for status in [
            DeliveryStatus::Delivered { at: None },
            DeliveryStatus::Read {
                at: Some("2026-12-11T12:00:00Z".parse().unwrap()),
            },
            DeliveryStatus::SentAsSms,
            DeliveryStatus::Failed,
        ] {
            let mut view = mine(1, "hi");
            view.delivery = Some(status);
            for width in [1u16, 4u16] {
                let wrapped =
                    wrap_message_with(&view, width, false, |_| false, None, (now, &tz), true);
                let state_lines: Vec<_> = wrapped
                    .lines
                    .iter()
                    .filter(|l| l.kind == LineKind::SendState)
                    .collect();
                assert_ne!(state_lines.len(), 0);
                for line in state_lines {
                    assert!(
                        line_cells(&line.line) <= usize::from(width),
                        "line {:?} exceeded width {width}",
                        line.line
                    );
                }
            }
        }
    }

    #[test]
    fn wrap_message_with_suppresses_reply_line_when_show_reply_is_false() {
        use super::{thread_footer_line, wrap_message_with};

        let mut view = mine(1, "sounds good");
        view.reply = Some(ReplyView::Quote("earlier note".to_owned()));
        view.reactions = vec![ReactionCount {
            kind: "love".to_owned(),
            count: 1,
            mine: false,
        }];
        view.delivery = Some(DeliveryStatus::Delivered { at: None });

        let wrapped = wrap_message_with(
            &view,
            40,
            false,
            |_| false,
            None,
            (Timestamp::UNIX_EPOCH, &TimeZone::UTC),
            false,
        );
        assert!(!wrapped.lines.iter().any(|l| l.kind == LineKind::Reply));
        assert_eq!(text(&wrapped), ["sounds good", "❤", "Delivered"]);

        let one = thread_footer_line(1, 40);
        assert_eq!(one.to_string(), "↳ 1 reply");
        assert_eq!(one.spans[0].style, REPLY_PREFIX);

        let many = thread_footer_line(3, 40);
        assert_eq!(many.to_string(), "↳ 3 replies");
        assert_eq!(many.spans[0].style, REPLY_PREFIX);

        let narrow = thread_footer_line(12, 8);
        assert!(line_cells(&narrow) <= 8);
    }
}
