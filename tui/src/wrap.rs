//! One message as the lines the conversation draws, and the measuring of text in terminal cells
//! that the rest of the window shares.

use std::ops::Range;

use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tapback_core::session::{
    AttachmentKind, AttachmentView, Body, MessageView, PreviewState, ReactionCount, ReplyView,
    SendState,
};
use textwrap::WordSeparator;
use textwrap::core::Word;
use textwrap::wrap_algorithms::wrap_first_fit;

const NAME: Style = Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD);
/// What tapback says about a message, as against what the message says.
const NOTE: Style = Style::new().add_modifier(Modifier::DIM.union(Modifier::ITALIC));
const PLACEHOLDER: Style = Style::new().fg(Color::Cyan);
const MY_REACTION: Style = Style::new().add_modifier(Modifier::BOLD);
const PENDING: Style = Style::new().add_modifier(Modifier::DIM);
const NOT_SENT: Style = Style::new().fg(Color::Red);
const MAYBE_SENT: Style = Style::new().fg(Color::Yellow);
const EDITED: &str = "(edited)";

/// `view` as lines no wider than `width` cells, in this order: the sender's name, in a group and
/// for others' messages; what it answers; a placeholder per attachment; its text, wrapped; its
/// reactions; how its send is going. The reactions and send state of the user's own messages are
/// right-aligned, to sit under the right edge of the message.
#[must_use]
pub fn wrap_message(view: &MessageView, width: u16, group: bool) -> Vec<Line<'static>> {
    wrap_message_with(view, width, group, false, |_| false)
}

/// Like [`wrap_message`], with inline photo captions reflecting preview state and any local decode
/// failure reported by `decode_failed`.
pub(crate) fn wrap_message_with(
    view: &MessageView,
    width: u16,
    group: bool,
    inline: bool,
    decode_failed: impl Fn(usize) -> bool,
) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    if let Some(name) = shown_sender(view, group) {
        lines.push(Line::styled(cut(&one_line(name), width), NAME));
    }
    let body = match &view.body {
        // Unsending withdraws the whole message, attachments and all.
        Body::Unsent => {
            lines.extend(fill("message unsent", width, NOTE));
            return lines;
        }
        Body::Text(text) => text_lines(text, view.edited, width),
        Body::Unsupported => fill("[message tapback can't show]", width, NOTE),
    };
    match &view.reply {
        Some(ReplyView::Quote(quote)) => {
            let quote = format!("↪ {}", one_line(quote));
            lines.push(Line::styled(cut(&quote, width), NOTE));
        }
        Some(ReplyView::Unknown) => lines.push(Line::styled(cut("↪ reply", width), NOTE)),
        None => {}
    }
    lines.extend(
        view.attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                caption_line(attachment, width, inline, decode_failed(index))
            }),
    );
    lines.extend(body);
    let mut under = reaction_lines(&view.reactions, width);
    if let Some(state) = view.send_state {
        let (label, style) = send_label(state);
        under.extend(fill(label, width, style));
    }
    if view.from_me {
        under = under.into_iter().map(Line::right_aligned).collect();
    }
    lines.extend(under);
    lines
}

/// Which of `wrap_message`'s lines for `view` are its attachments' placeholders, one line each,
/// in the attachments' order. Empty for an unsent message, which shows none.
#[must_use]
pub fn placeholder_lines(view: &MessageView, group: bool) -> Range<usize> {
    if view.body == Body::Unsent {
        return 0..0;
    }
    let start =
        usize::from(shown_sender(view, group).is_some()) + usize::from(view.reply.is_some());
    start..start + view.attachments.len()
}

/// The name above a message: only a group has more than one other sender to tell apart.
fn shown_sender(view: &MessageView, group: bool) -> Option<&str> {
    view.sender.as_deref().filter(|_| group && !view.from_me)
}

fn text_lines(text: &str, edited: bool, width: usize) -> Vec<Line<'static>> {
    let text = clean(text);
    // An attachment-only message has empty text, which gets no row of its own.
    let mut lines = if text.trim().is_empty() {
        Vec::new()
    } else {
        fill(&text, width, Style::new())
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

/// `text` wrapped to `width` cells: between words where Unicode allows a line break, and between
/// graphemes in a word wider than the line.
fn fill(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    text.split('\n')
        .flat_map(|paragraph| wrap_paragraph(paragraph, width))
        .flat_map(|line| split(&line, width))
        .map(|line| Line::styled(line, style))
        .collect()
}

/// One paragraph in lines of at most `width` cells, broken only where Unicode allows, so a word
/// wider than the line is left whole on a line of its own.
fn wrap_paragraph(paragraph: &str, width: usize) -> Vec<String> {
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
            let mut text = String::new();
            for (number, word) in line.iter().enumerate() {
                if number > 0 {
                    text.push_str(line[number - 1].whitespace);
                }
                text.push_str(word.word);
            }
            text
        })
        .collect()
}

/// `line` in pieces no wider than `width` cells, broken between graphemes, never inside one as
/// breaking between chars could.
fn split(line: &str, width: usize) -> Vec<String> {
    if cells(line) <= width {
        return vec![line.to_owned()];
    }
    let mut pieces = Vec::new();
    let mut piece = String::new();
    let mut used = 0;
    for (_, grapheme, wide) in graphemes(line) {
        if used > 0 && used + wide > width {
            pieces.push(std::mem::take(&mut piece));
            used = 0;
        }
        piece.push_str(grapheme);
        used += wide;
    }
    pieces.push(piece);
    pieces
}

/// One attachment's caption line at `width` cells. When `inline` is true, photos show their
/// preview status after the size; a name too long for the line is cut before the size and status
/// suffix.
#[must_use]
pub fn caption_line(
    attachment: &AttachmentView,
    width: usize,
    inline: bool,
    decode_failed: bool,
) -> Line<'static> {
    let kind = match attachment.kind {
        AttachmentKind::Missing => {
            return Line::styled(cut("[attachment missing]", width), PLACEHOLDER);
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
    let text = if room == 0 {
        cut(&format!("{head}{name}{tail}"), width)
    } else {
        format!("{head}{}{tail}", cut(&name, room))
    };
    Line::styled(text, PLACEHOLDER)
}

/// Reactions as emoji with counts, two spaces apart, a reaction never split across lines.
fn reaction_lines(reactions: &[ReactionCount], width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut line = Line::default();
    let mut used = 0;
    for reaction in reactions {
        let shown = cut(
            &format!("{} {}", emoji(&reaction.kind), reaction.count),
            width,
        );
        let wide = cells(&shown);
        if used > 0 && used + 2 + wide > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            line.push_span("  ");
            used += 2;
        }
        let style = if reaction.mine {
            MY_REACTION
        } else {
            Style::new()
        };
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
        SendState::Sending => ("sending…", PENDING),
        SendState::Sent => ("sent", PENDING),
        SendState::NotSent => ("not sent", NOT_SENT),
        SendState::MaybeSent => ("may not have sent — check your phone", MAYBE_SENT),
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::layout::Alignment;
    use ratatui::style::Modifier;
    use ratatui::text::Line;
    use tapback_core::session::{
        AttachmentKind, AttachmentView, Body, PreviewState, ReactionCount, ReplyView, SendState,
    };

    use super::{caption_line, cells, cut, line_cells, placeholder_lines, size, wrap_message};
    use crate::test_support::{message, mine};

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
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
        let lines = wrap_message(&message(1, &input), 30, false);
        for line in &lines {
            assert!(line_cells(line) <= 30, "{line:?}");
            assert!(line.width() <= 30, "{line:?}");
        }
        let drawn: String = text(&lines)
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let sent: String = input.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(drawn, sent);
        assert!(lines.len() > 2_000 / 30, "{} lines", lines.len());
    }

    #[test]
    fn a_family_emoji_is_never_split() {
        let family = "👩‍👩‍👧‍👦";
        let lines = text(&wrap_message(&message(1, &family.repeat(20)), 10, false));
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
    fn placeholders_name_the_kind_and_size() {
        let mut view = message(1, "");
        view.attachments = vec![
            attachment(AttachmentKind::Photo, "IMG_0001.HEIC", Some(2_100_000)),
            attachment(AttachmentKind::File, "notes.pdf", Some(120_000)),
            attachment(AttachmentKind::Missing, "gone.png", Some(5)),
            attachment(AttachmentKind::Photo, "unsized.jpg", None),
        ];
        assert_eq!(
            text(&wrap_message(&view, 40, false)),
            [
                "[photo IMG_0001.HEIC · 2.1 MB]",
                "[file notes.pdf · 120 KB]",
                "[attachment missing]",
                "[photo unsized.jpg]",
            ]
        );
    }

    #[test]
    fn a_long_attachment_name_is_cut_and_keeps_its_size() {
        let mut view = message(1, "");
        let name = format!("{}.jpg", "a".repeat(40));
        view.attachments = vec![attachment(AttachmentKind::Photo, &name, Some(2_100_000))];
        assert_eq!(
            text(&wrap_message(&view, 24, false)),
            ["[photo aaaaaa… · 2.1 MB]"]
        );
        assert_eq!(text(&wrap_message(&view, 12, false)), ["[photo aaaa…"]);
    }

    #[test]
    fn unsent_and_unsupported_say_so() {
        let mut view = message(1, "withdrawn words");
        view.body = Body::Unsent;
        view.reply = Some(ReplyView::Unknown);
        view.attachments = vec![attachment(AttachmentKind::Photo, "a.jpg", None)];
        assert_eq!(
            text(&wrap_message(&view, 40, true)),
            ["Avery Example", "message unsent"]
        );
        assert!(placeholder_lines(&view, true).is_empty());
        view.body = Body::Unsupported;
        view.reply = None;
        view.attachments.clear();
        assert_eq!(
            text(&wrap_message(&view, 40, false)),
            ["[message tapback can't show]"]
        );
    }

    #[test]
    fn edited_follows_the_text() {
        let mut view = message(1, "fixed typo");
        view.edited = true;
        assert_eq!(
            text(&wrap_message(&view, 40, false)),
            ["fixed typo (edited)"]
        );
        assert_eq!(
            text(&wrap_message(&view, 12, false)),
            ["fixed typo", "(edited)"]
        );
        view.body = Body::Text(String::new());
        view.attachments = vec![attachment(AttachmentKind::Photo, "a.jpg", None)];
        assert_eq!(
            text(&wrap_message(&view, 40, false)),
            ["[photo a.jpg]", "(edited)"]
        );
    }

    #[test]
    fn reactions_are_emoji_with_counts() {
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
        let lines = wrap_message(&view, 80, false);
        assert_eq!(
            text(&lines),
            ["hi", "❤ 1  👍 2  👎 3  😂 4  ‼ 5  ❓ 6  🎉 7"]
        );
        for span in &lines[1].spans {
            let bold = span.style.add_modifier.contains(Modifier::BOLD);
            assert_eq!(bold, span.content.starts_with('👍'), "{span:?}");
        }
        assert_eq!(
            text(&wrap_message(&view, 12, false)),
            ["hi", "❤ 1  👍 2", "👎 3  😂 4", "‼ 5  ❓ 6", "🎉 7"]
        );
    }

    #[test]
    fn replies_quote_their_target_or_say_reply() {
        let mut view = message(1, "agreed");
        view.reply = Some(ReplyView::Quote("see you\nat noon".to_owned()));
        assert_eq!(
            text(&wrap_message(&view, 40, false)),
            ["↪ see you at noon", "agreed"]
        );
        assert_eq!(text(&wrap_message(&view, 10, false))[0], "↪ see you…");
        view.reply = Some(ReplyView::Unknown);
        assert_eq!(text(&wrap_message(&view, 40, false)), ["↪ reply", "agreed"]);
    }

    #[test]
    fn names_show_for_others_in_groups_on_one_line() {
        let theirs = message(1, "hello");
        assert_eq!(
            text(&wrap_message(&theirs, 40, true)),
            ["Avery Example", "hello"]
        );
        assert_eq!(text(&wrap_message(&theirs, 40, false)), ["hello"]);
        assert_eq!(text(&wrap_message(&mine(2, "hi"), 40, true)), ["hi"]);
        assert_eq!(text(&wrap_message(&theirs, 8, true)), ["Avery E…", "hello"]);
    }

    #[test]
    fn placeholder_lines_are_the_placeholders() {
        let mut view = message(1, "caption");
        view.reply = Some(ReplyView::Unknown);
        view.attachments = vec![
            attachment(AttachmentKind::Photo, "a.jpg", None),
            attachment(AttachmentKind::File, "b.pdf", None),
        ];
        for group in [false, true] {
            let lines = text(&wrap_message(&view, 40, group));
            assert_eq!(
                lines[placeholder_lines(&view, group)],
                ["[photo a.jpg]", "[file b.pdf]"]
            );
        }
    }

    #[test]
    fn send_states_sit_under_the_right_edge() {
        for (state, label) in [
            (SendState::Sending, "sending…"),
            (SendState::Sent, "sent"),
            (SendState::NotSent, "not sent"),
            (SendState::MaybeSent, "may not have sent — check your phone"),
        ] {
            let mut view = mine(1, "on my way");
            view.send_state = Some(state);
            let lines = wrap_message(&view, 40, false);
            assert_eq!(text(&lines), ["on my way", label]);
            assert_eq!(lines[0].alignment, None);
            assert_eq!(lines[1].alignment, Some(Alignment::Right));
        }
        let mut view = mine(1, "ok");
        view.send_state = Some(SendState::MaybeSent);
        assert_eq!(
            text(&wrap_message(&view, 20, false)),
            ["ok", "may not have sent —", "check your phone"]
        );
    }

    #[test]
    fn control_characters_become_spaces() {
        let mut view = message(1, "tab\there\r\nnext\u{1b}[1m");
        view.sender = Some("Avery\nExample".to_owned());
        assert_eq!(
            text(&wrap_message(&view, 40, true)),
            ["Avery Example", "tab here", "next [1m"]
        );
    }

    #[test]
    fn captions_reflect_inline_preview_states() {
        let mut photo = attachment(AttachmentKind::Photo, "IMG_0001.HEIC", Some(2_100_000));
        let line_text = |att: &AttachmentView, width, inline, decode_failed| {
            text(&[caption_line(att, width, inline, decode_failed)])
                .into_iter()
                .next()
                .unwrap()
        };

        assert_eq!(
            line_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB · click to load]"
        );

        photo.preview = PreviewState::Loading;
        assert_eq!(
            line_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB · loading…]"
        );

        photo.preview = PreviewState::Ready(PathBuf::from("/tmp/p.jpg"));
        assert_eq!(
            line_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB]"
        );
        assert_eq!(
            line_text(&photo, 60, true, true),
            "[photo IMG_0001.HEIC · 2.1 MB · couldn't load]"
        );

        photo.preview = PreviewState::Failed("sips failed".to_owned());
        assert_eq!(
            line_text(&photo, 60, true, false),
            "[photo IMG_0001.HEIC · 2.1 MB · couldn't load]"
        );

        // Without size.
        let mut no_size = attachment(AttachmentKind::Photo, "pic.jpg", None);
        assert_eq!(
            line_text(&no_size, 40, true, false),
            "[photo pic.jpg · click to load]"
        );
        no_size.preview = PreviewState::Loading;
        assert_eq!(
            line_text(&no_size, 40, true, false),
            "[photo pic.jpg · loading…]"
        );
        no_size.preview = PreviewState::Ready(PathBuf::from("/tmp/u.jpg"));
        assert_eq!(line_text(&no_size, 40, true, false), "[photo pic.jpg]");
        assert_eq!(
            line_text(&no_size, 40, true, true),
            "[photo pic.jpg · couldn't load]"
        );

        // Long names truncate before size and suffix.
        let mut long = attachment(
            AttachmentKind::Photo,
            &format!("{}.jpg", "a".repeat(40)),
            Some(2_100_000),
        );
        assert_eq!(
            line_text(&long, 38, true, false),
            "[photo aaaa… · 2.1 MB · click to load]"
        );
        long.preview = PreviewState::Loading;
        assert_eq!(
            line_text(&long, 34, true, false),
            "[photo aaaaa… · 2.1 MB · loading…]"
        );
        long.preview = PreviewState::Failed("err".to_owned());
        assert_eq!(
            line_text(&long, 40, true, false),
            "[photo aaaaaa… · 2.1 MB · couldn't load]"
        );

        // inline = false and non-photo attachments keep exact v1 placeholders.
        for preview in [
            PreviewState::None,
            PreviewState::Loading,
            PreviewState::Ready(PathBuf::from("/tmp/p.jpg")),
            PreviewState::Failed("err".to_owned()),
        ] {
            photo.preview = preview;
            assert_eq!(
                line_text(&photo, 60, false, false),
                "[photo IMG_0001.HEIC · 2.1 MB]"
            );
            assert_eq!(
                line_text(&photo, 60, false, true),
                "[photo IMG_0001.HEIC · 2.1 MB]"
            );
        }
        let file = attachment(AttachmentKind::File, "notes.pdf", Some(120_000));
        assert_eq!(
            line_text(&file, 60, true, true),
            "[file notes.pdf · 120 KB]"
        );
        let missing = attachment(AttachmentKind::Missing, "gone.png", Some(5));
        assert_eq!(line_text(&missing, 60, true, true), "[attachment missing]");
    }
}
