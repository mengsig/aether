//! Cell family: notices (`• ` dim sentence), errors (`✗` red, `└` cause, hint) and compaction. Owner: W2.
//! Handles `CellModel::{Notice, Error, Compaction}`.

use std::borrow::Cow;

use aether_core::note::NoteLevel;
use ratatui::text::Line;

use unicode_width::UnicodeWidthStr;

use super::text::{
    Layout, cap_layout, clean, plain, span, truncate, under, width_of, wrap_text_layout,
};
use super::{Tone, bullet};
use crate::app::transcript::{CellModel, CompactionState, NoticeKind, NoticeText};
use crate::format;
use crate::ui::markdown;
use crate::ui::text_width::display_width;
use crate::ui::theme::tokens::Theme;

/// Rows an error's cause takes in the compact view.
const CAUSE_ROWS: usize = 3;

pub fn display_lines(cell: &CellModel, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    layout(cell, width, false, theme).into_lines()
}

/// Details: an error's whole cause.
pub fn detail_lines(cell: &CellModel, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    layout(cell, width, true, theme).into_lines()
}

pub fn plain_lines(cell: &CellModel, width: u16) -> Vec<String> {
    plain(&display_lines(cell, width, &super::plain_theme()))
}

pub fn layout(cell: &CellModel, width: u16, detail: bool, theme: &Theme) -> Layout {
    let width = usize::from(width);
    match cell {
        CellModel::Notice {
            kind: NoticeKind::ClientError,
            text,
        } => error(text, None, None, width, theme, detail),
        CellModel::Notice {
            kind: kind @ (NoticeKind::Trigger { .. } | NoticeKind::Note(_) | NoticeKind::Echo),
            text,
        } => post(kind, text, width, theme, detail),
        CellModel::Notice { text, .. } => {
            let mut rows = sentence(Tone::Neutral, &authored(text, theme), width, theme);
            if detail && let Some(payload) = text.detail_payload() {
                rows.append(sentence(Tone::Neutral, payload, width, theme));
            }
            rows
        }
        CellModel::Error {
            message,
            cause,
            hint,
        } => error(
            message,
            cause.as_deref(),
            hint.as_ref().map(|h| authored(h, theme)).as_deref(),
            width,
            theme,
            detail,
        ),
        CellModel::Compaction(state) => compaction(state, width, theme, detail),
        _ => Layout::default(),
    }
}

const COMPACTION_FAILED_HINT: &str =
    "Nothing was lost: the agent keeps its full context and carries on. Run /compact to try again.";

fn compaction(state: &CompactionState, width: usize, theme: &Theme, detail: bool) -> Layout {
    match state {
        CompactionState::Active => {
            let text = format!(
                "Compacting context {} summarizing older turns, usually within a minute or two",
                theme.glyphs().dot
            );
            let row = vec![
                bullet(theme, Tone::Active),
                span(" ", theme.text()),
                span(text, theme.text()),
            ];
            Layout::unmapped(vec![Line::from(truncate(row, width, theme))])
        }
        CompactionState::Done {
            before,
            after,
            by,
            duration_ms,
        } => {
            let dot = theme.glyphs().dot;
            let mut text = "Compacted context".to_owned();
            // An unknown side says nothing rather than guess.
            if let (Some(before), Some(after)) = (before, after) {
                text.push_str(&format!(
                    " {dot} {} {} {} tokens",
                    format::tokens(*before),
                    arrow(theme),
                    format::tokens(*after)
                ));
            }
            if let Some(by) = by {
                text.push_str(&format!(" {dot} by {}", folder_name(by)));
            }
            if let Some(ms) = duration_ms {
                text.push_str(&format!(" in {}", format::took(*ms)));
            }
            sentence(Tone::Neutral, &text, width, theme)
        }
        CompactionState::Failed { error: e } => error(
            "Compaction failed",
            Some(e),
            Some(COMPACTION_FAILED_HINT),
            width,
            theme,
            detail,
        ),
    }
}

/// The engine or provider that folded a context, as people know it.
fn folder_name(provider: &str) -> &str {
    match provider {
        "claude-code" => "Claude Code",
        "anthropic" => "the Anthropic API",
        other => other,
    }
}

fn authored<'a>(text: &'a NoticeText, theme: &Theme) -> Cow<'a, str> {
    if theme.ascii() {
        text.ascii(theme.glyphs().dot)
    } else {
        Cow::Borrowed(text)
    }
}

fn arrow(theme: &Theme) -> &'static str {
    if theme.ascii() { "->" } else { "→" }
}

/// A posted notice: a dashed header naming its kind and subject, then the
/// body behind a gutter. Triggers keep to one body row until details open.
fn post(
    kind: &NoticeKind,
    notice: &NoticeText,
    width: usize,
    theme: &Theme,
    detail: bool,
) -> Layout {
    let text = authored(notice, theme);
    let Post {
        kind: label,
        id,
        body,
    } = Post::of(kind, &text, notice.first_separator());
    let hue = match kind {
        NoticeKind::Note(NoteLevel::Info) => theme.accent(),
        NoticeKind::Note(NoteLevel::Applied) => theme.success(),
        NoticeKind::Note(NoteLevel::Refused) => theme.failure(),
        _ => theme.secondary(),
    };
    let gutter = vec![span(format!("{} ", theme.glyphs().pipe), theme.rule())];
    let mut rows = headed(&label, id.as_deref(), hue, width, detail, theme);
    let body = clean(&body);
    if body.trim().is_empty() && !(detail && notice.detail_payload().is_some()) {
        return rows;
    }
    let style = match kind {
        NoticeKind::Note(_) => theme.text(),
        _ => theme.secondary(),
    };
    if matches!(kind, NoticeKind::Trigger { .. }) && !detail {
        let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut row = gutter.clone();
        row.push(span(flat, style));
        rows.push(Line::from(truncate(row, width, theme)), Default::default());
        return rows;
    }
    rows.append(wrap_text_layout(
        &body,
        style,
        width,
        gutter.clone(),
        gutter.clone(),
    ));
    if detail && let Some(payload) = notice.detail_payload() {
        rows.append(wrap_text_layout(
            payload,
            theme.secondary(),
            width,
            gutter.clone(),
            gutter,
        ));
    }
    rows
}

/// Cells that open with the dashed header, whose subject it may cut.
pub fn has_dashed_header(cell: &CellModel) -> bool {
    matches!(
        cell,
        CellModel::Post { .. }
            | CellModel::Notice {
                kind: NoticeKind::Trigger { .. } | NoticeKind::Note(_) | NoticeKind::Echo,
                ..
            }
    )
}

/// What a posted notice says it is, who it is about, and what it says.
struct Post {
    kind: String,
    id: Option<String>,
    body: String,
}

impl Post {
    /// `separator` is where the TUI joined the trigger's source to its
    /// payload; a source may hold the same glyph itself.
    fn of(kind: &NoticeKind, text: &str, separator: Option<usize>) -> Self {
        let (source, rest) = match kind {
            NoticeKind::Trigger { .. } => {
                let (head, rest) = match separator.filter(|at| text.is_char_boundary(*at)) {
                    // Past the glyph, whichever set drew it, and the space after it.
                    Some(at) => (
                        text[..at].trim_end(),
                        text[at..].split_once(' ').map_or("", |(_, rest)| rest),
                    ),
                    None => (text, ""),
                };
                match head.strip_prefix("Trigger from ") {
                    Some(source) => (Some(source), rest),
                    None => (None, text),
                }
            }
            _ => (None, text),
        };
        let source = source.filter(|s| !s.is_empty());
        let label = match kind {
            NoticeKind::Trigger { .. } => "Trigger",
            NoticeKind::Echo => "Command",
            NoticeKind::Note(level) => level_label(*level),
            _ => "Notice",
        };
        if let Some((title, id, body)) = titled(rest) {
            let kind = match kind {
                NoticeKind::Note(level) => leveled(*level, title),
                _ => title.to_owned(),
            };
            let subject = match source {
                Some(source) => format!("{source} / {id}"),
                None => id.to_owned(),
            };
            debug_assert!(!kind.is_empty() && !subject.is_empty());
            return Self {
                kind,
                id: Some(subject),
                body: body.to_owned(),
            };
        }
        Self {
            kind: label.to_owned(),
            id: source.map(str::to_owned),
            body: rest.to_owned(),
        }
    }
}

/// The header word of an untitled note at `level`.
fn level_label(level: NoteLevel) -> &'static str {
    match level {
        NoteLevel::Info => "Note",
        NoteLevel::Applied => "Applied",
        NoteLevel::Refused => "Refused",
    }
}

/// A titled note's header kind. Hue alone would carry an applied or refused
/// level, which plain text loses; it leads so a cut header still names it.
fn leveled(level: NoteLevel, title: &str) -> String {
    debug_assert!(!title.is_empty(), "a titled note has a title");
    let label = level_label(level);
    match level {
        NoteLevel::Applied | NoteLevel::Refused if !title.eq_ignore_ascii_case(label) => {
            format!("{label}: {title}")
        }
        _ => title.to_owned(),
    }
}

/// `Outcome (qi_01…): Done: …` as `("Outcome", "qi_01…", "Done: …")`.
fn titled(text: &str) -> Option<(&str, &str, &str)> {
    let (kind, rest) = text.split_once(" (")?;
    let (id, body) = rest.split_once(')')?;
    let word = |c: char| c.is_alphabetic() || c == ' ';
    let kind_ok = kind.chars().next().is_some_and(char::is_uppercase)
        && kind.chars().all(word)
        && kind.len() <= 24;
    let id_ok = !id.is_empty() && id.len() <= 64 && !id.contains(char::is_whitespace);
    if !(kind_ok && id_ok) {
        return None;
    }
    let body = match body.strip_prefix(':') {
        Some(body) => body,
        None if body.is_empty() => body,
        None => return None,
    };
    Some((kind, id, body.trim_start()))
}

/// An important host note: the dashed header, then its markdown behind the gutter.
pub fn host_post(text: &str, level: NoteLevel, width: u16, detail: bool, theme: &Theme) -> Layout {
    let width = usize::from(width);
    let (kind, id, body) = titled(text).map_or_else(
        || (level_label(level).to_owned(), None, text),
        |(title, id, body)| (leveled(level, title), Some(id), body),
    );
    let mut rows = headed(&kind, id, theme.accent(), width, detail, theme);
    let gutter = span(format!("{} ", theme.glyphs().pipe), theme.rule());
    let prefix = gutter.content.width();
    let mut body = markdown::render_layout(body, width.saturating_sub(prefix), theme.text(), theme);
    for (row, source) in body.rows_mut() {
        source.prefix += prefix;
        row.spans.insert(0, gutter.clone());
    }
    rows.append(body);
    rows
}

/// The dashed header; when it cuts the kind or the subject, details give
/// what it cut whole on the gutter rows below.
fn headed(
    kind: &str,
    id: Option<&str>,
    hue: ratatui::style::Style,
    width: usize,
    detail: bool,
    theme: &Theme,
) -> Layout {
    let (header, cut) = dashed_header(kind, id, hue, width, theme);
    let mut rows = Layout::unmapped(vec![header]);
    if !detail {
        return rows;
    }
    let whole = match (cut, id) {
        (Cut::Kind, Some(id)) => format!("{kind} {} {id}", theme.glyphs().dot),
        (Cut::Kind, None) => kind.to_owned(),
        (Cut::Subject, Some(id)) => id.to_owned(),
        (Cut::None, _) | (Cut::Subject, None) => return rows,
    };
    let gutter = vec![span(format!("{} ", theme.glyphs().pipe), theme.rule())];
    rows.append(wrap_text_layout(
        &clean(&whole),
        theme.secondary(),
        width,
        gutter.clone(),
        gutter,
    ));
    rows
}

/// What a dashed header could not show whole; a cut kind leaves no room
/// for the subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    None,
    Subject,
    Kind,
}

/// `╌╌ Outcome · qi_01M8… ╌╌╌╌╌╌╌╌`: the kind, the subject cut with an
/// ellipsis rather than wrapped, and dashes out to the full width.
fn dashed_header(
    kind: &str,
    id: Option<&str>,
    hue: ratatui::style::Style,
    width: usize,
    theme: &Theme,
) -> (Line<'static>, Cut) {
    let g = theme.glyphs();
    let lead = format!("{0}{0} ", g.dash);
    // Room for the id: the lead, the kind, ` · `, a space and two dashes stay.
    // Measured as `truncate` measures, or a cut it makes goes unflagged.
    let fixed = display_width(&lead) + display_width(kind) + 3 + 1 + 2;
    let room = width.saturating_sub(fixed);
    let subject_cut = id.is_some_and(|id| display_width(&clean(id)) > room || room < 2);
    // The lead, the kind and the space before the dashes must fit uncut.
    let cut = if display_width(&lead) + display_width(kind) + 1 > width {
        Cut::Kind
    } else if subject_cut {
        Cut::Subject
    } else {
        Cut::None
    };
    let id = id
        .filter(|_| room >= 2)
        .map(|id| truncate(vec![span(clean(id), theme.secondary())], room, theme));
    let mut row = vec![
        span(lead, theme.rule()),
        span(kind.to_owned(), hue.patch(theme.title())),
    ];
    if let Some(id) = id {
        row.push(span(format!(" {} ", g.dot), theme.rule()));
        row.extend(id);
    }
    row.push(span(" ", theme.rule()));
    let used = width_of(&row);
    row.push(span(
        g.dash
            .repeat(width.saturating_sub(used) / g.dash.width().max(1)),
        theme.rule(),
    ));
    (Line::from(truncate(row, width, theme)), cut)
}

/// `• ` and one dim sentence, wrapped under a 2-column indent.
fn sentence(tone: Tone, text: &str, width: usize, theme: &Theme) -> Layout {
    let first = vec![bullet(theme, tone), span(" ", theme.text())];
    wrap_text_layout(
        &clean(text),
        theme.secondary(),
        width,
        first,
        vec![span("  ", theme.text())],
    )
}

/// `✗ message` red, `└ cause` dim, then the action hint dim.
fn error(
    message: &str,
    cause: Option<&str>,
    hint: Option<&str>,
    width: usize,
    theme: &Theme,
    detail: bool,
) -> Layout {
    let first = vec![
        span(theme.glyphs().failed, theme.failure().patch(theme.title())),
        span(" ", theme.text()),
    ];
    let mut rows = wrap_text_layout(
        &clean(message),
        theme.failure(),
        width,
        first,
        vec![span("  ", theme.text())],
    );
    let inner = width.saturating_sub(4);
    let mut below = Layout::default();
    if let Some(cause) = cause.filter(|c| !c.trim().is_empty()) {
        let cause = wrap_text_layout(
            &clean(cause.trim()),
            theme.secondary(),
            inner,
            Vec::new(),
            Vec::new(),
        );
        below.append(if detail {
            cause
        } else {
            cap_layout(cause, CAUSE_ROWS, inner, theme)
        });
    }
    if let Some(hint) = hint {
        below.append(wrap_text_layout(
            &clean(hint),
            theme.secondary(),
            inner,
            Vec::new(),
            Vec::new(),
        ));
    }
    rows.append(under(below, theme));
    rows
}
