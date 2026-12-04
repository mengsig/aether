//! Source fields shared by dashed notices and Find. Only the selected field needs a byte range.

use ratatui::style::Style;
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

use super::*;
use crate::app::App;
use crate::ui::cells::text::RowSource;
use crate::ui::transcript::highlight_line;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Title,
    Subject,
    ScheduleId,
    Body,
    Payload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FieldHit {
    pub(super) field: Field,
    start: usize,
    end: usize,
}

impl FieldHit {
    pub(super) fn shifted(self, offset: usize) -> Self {
        Self {
            start: self.start + offset,
            end: self.end + offset,
            ..self
        }
    }

    pub(super) fn mark_header(
        self,
        line: &mut Line<'static>,
        title: &str,
        subject: Option<&str>,
        theme: &Theme,
    ) -> bool {
        let (index, field) = match self.field {
            Field::Title => (1, title),
            Field::Subject => (3, subject.unwrap_or_default()),
            _ => return false,
        };
        let Some(part) = line.spans.get(index) else {
            return false;
        };
        // Truncation puts the ellipsis in its own span. Only the source prefix is searchable.
        if (part.content == theme.glyphs().ellipsis && part.content != field)
            || !part.content.starts_with(&field[..self.end])
        {
            return false;
        }
        let offset: usize = line.spans[..index].iter().map(|s| s.content.len()).sum();
        highlight_line(
            line,
            &[(offset + self.start, offset + self.end)],
            theme.find_hit(true),
        );
        true
    }
}

#[derive(Clone, Debug)]
enum BodyKind {
    Host,
    Note(NoteLevel),
    Trigger,
    Command,
}

#[derive(Clone, Debug)]
pub(crate) struct NoticeFields {
    post: Post,
    kind: BodyKind,
    schedule: Option<String>,
    payload: Option<String>,
}

impl NoticeFields {
    pub(super) fn posted(kind: &NoticeKind, text: &NoticeText, theme: &Theme) -> Self {
        let mut post = Post::of(kind, &authored(text, theme), text.first_separator());
        post.body = clean(&post.body);
        post.id = post.id.map(|subject| clean(&subject));
        let kind = match kind {
            NoticeKind::Note(level) => BodyKind::Note(*level),
            NoticeKind::Trigger { .. } => BodyKind::Trigger,
            NoticeKind::Echo => BodyKind::Command,
            _ => unreachable!("only posted notices have a dashed header"),
        };
        Self {
            post,
            kind,
            schedule: None,
            payload: text.detail_payload().map(clean),
        }
    }

    pub(super) fn host(text: &str, level: NoteLevel) -> Self {
        let (kind, id, body) = titled(text).map_or_else(
            || (level_label(level).to_owned(), None, text),
            |(title, id, body)| (leveled(level, title), Some(clean(id)), body),
        );
        Self {
            post: Post {
                kind,
                id,
                body: clean(body),
            },
            kind: BodyKind::Host,
            schedule: None,
            payload: None,
        }
    }

    pub(crate) fn for_find(model: &CellModel, app: &App) -> Self {
        if let CellModel::Post { text, level } = model {
            return Self::host(text, *level);
        }
        let named = model.with_names(|id| app.name_of_id(id));
        let model = named.as_ref().unwrap_or(model);
        let scheduled = model.with_schedule_name(
            |id| {
                app.schedules
                    .jobs
                    .iter()
                    .find(|job| job.id == id)
                    .map(|job| job.name.clone())
            },
            false,
        );
        let CellModel::Notice { kind, text } = scheduled.as_ref().unwrap_or(model) else {
            unreachable!("Find indexes only dashed notices here")
        };
        let mut fields = Self::posted(kind, text, &app.theme);
        if scheduled.is_some()
            && let NoticeKind::Trigger { schedule: Some(id) } = kind
        {
            fields.schedule = Some(id.to_string());
        }
        fields
    }

    pub(crate) fn hits(
        &self,
        mut ranges: impl FnMut(&str) -> Vec<(usize, usize)>,
    ) -> Vec<FieldHit> {
        [
            (Field::Title, Some(self.post.kind.as_str())),
            (Field::Subject, self.post.id.as_deref()),
            (Field::ScheduleId, self.schedule.as_deref()),
            (Field::Body, Some(self.post.body.as_str())),
            (Field::Payload, self.payload.as_deref()),
        ]
        .into_iter()
        .filter_map(|(field, text)| Some((field, text?)))
        .flat_map(|(field, text)| {
            ranges(text)
                .into_iter()
                .map(move |(start, end)| FieldHit { field, start, end })
        })
        .collect()
    }

    pub(crate) fn layout(
        &self,
        width: usize,
        detail: bool,
        theme: &Theme,
        hit: Option<FieldHit>,
    ) -> Layout {
        let hue = match self.kind {
            BodyKind::Note(NoteLevel::Refused) => theme.failure(),
            BodyKind::Note(NoteLevel::Applied) => theme.success(),
            BodyKind::Note(NoteLevel::Info) | BodyKind::Host => theme.accent(),
            _ => theme.secondary(),
        };
        let on = |field| hit.filter(|hit| hit.field == field);
        let head = hit.filter(|hit| matches!(hit.field, Field::Title | Field::Subject));
        let mut rows = headed(
            &self.post.kind,
            self.post.id.as_deref(),
            hue,
            width,
            detail,
            theme,
            head,
        );
        if let Some(id) = &self.schedule
            && (detail || on(Field::ScheduleId).is_some())
        {
            rows.append(focused_text(
                id,
                on(Field::ScheduleId),
                theme.secondary(),
                width,
                theme,
            ));
        }
        if !self.post.body.trim().is_empty()
            || self.payload.is_some() && detail
            || on(Field::Body).is_some()
        {
            rows.append(self.body_layout(width, detail, theme, on(Field::Body)));
        }
        if let Some(payload) = &self.payload
            && (detail || on(Field::Payload).is_some())
        {
            rows.append(focused_text(
                payload,
                on(Field::Payload),
                theme.secondary(),
                width,
                theme,
            ));
        }
        rows
    }

    fn body_layout(
        &self,
        width: usize,
        detail: bool,
        theme: &Theme,
        hit: Option<FieldHit>,
    ) -> Layout {
        let body = &self.post.body;
        let style = match self.kind {
            BodyKind::Note(_) | BodyKind::Host => theme.text(),
            _ => theme.secondary(),
        };
        if hit.is_none() {
            match self.kind {
                BodyKind::Host => return markdown_body(body, width, theme),
                BodyKind::Trigger if !detail => {
                    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
                    let parts = vec![
                        span(format!("{} ", theme.glyphs().pipe), theme.rule()),
                        span(flat, style),
                    ];
                    return Layout::unmapped(vec![Line::from(truncate(parts, width, theme))]);
                }
                _ => {}
            }
        }
        focused_text(body, hit, style, width, theme)
    }
}

pub(super) fn focused_text(
    text: &str,
    hit: Option<FieldHit>,
    style: Style,
    width: usize,
    theme: &Theme,
) -> Layout {
    let gutter = vec![span(format!("{} ", theme.glyphs().pipe), theme.rule())];
    let Some(hit) = hit else {
        return wrap_text_layout(text, style, width, gutter.clone(), gutter);
    };
    debug_assert!(hit.start < hit.end && hit.end <= text.len());
    debug_assert!(text.is_char_boundary(hit.start) && text.is_char_boundary(hit.end));
    // Keep the matched source line literal, including spaces and markdown punctuation.
    let line_start = text[..hit.start].rfind('\n').map_or(0, |at| at + 1);
    let line_end = text[hit.end..]
        .find('\n')
        .map_or(text.len(), |at| hit.end + at);
    let mut rows = Layout::default();
    if line_start > 0 {
        rows.append(wrap_text_layout(
            &text[..line_start - 1],
            style,
            width,
            gutter.clone(),
            gutter.clone(),
        ));
    }
    let relative = FieldHit {
        start: hit.start - line_start,
        end: hit.end - line_start,
        ..hit
    };
    rows.append(matched_line(
        &text[line_start..line_end],
        relative,
        style,
        width,
        theme,
    ));
    if let Some(after) = text[line_end..].strip_prefix('\n') {
        rows.append(wrap_text_layout(
            after,
            style,
            width,
            gutter.clone(),
            gutter,
        ));
    }
    rows
}

fn matched_line(text: &str, hit: FieldHit, style: Style, width: usize, theme: &Theme) -> Layout {
    let prefix = if width > 2 {
        format!("{} ", theme.glyphs().pipe)
    } else {
        String::new()
    };
    let room = width.saturating_sub(display_width(&prefix)).max(1);
    let mut rows = Layout::default();
    for (index, (from, part)) in literal_rows(text, room).into_iter().enumerate() {
        let to = from + part.len();
        let mut line = Line::from(vec![
            span(prefix.clone(), theme.rule()),
            span(part.to_owned(), style),
        ]);
        if from < hit.end && hit.start < to {
            let range = (
                prefix.len() + hit.start.max(from) - from,
                prefix.len() + hit.end.min(to) - from,
            );
            highlight_line(&mut line, &[range], theme.find_hit(true));
        }
        rows.push(
            line,
            RowSource {
                prefix: display_width(&prefix),
                continues: (index > 0).then_some(0),
            },
        );
    }
    rows
}

/// Keep every source byte (even a space at the break) so offsets map directly to the row.
fn literal_rows(text: &str, room: usize) -> Vec<(usize, &str)> {
    debug_assert!(room > 0);
    debug_assert!(!text.contains('\n'));
    let mut rows = Vec::new();
    let (mut start, mut at, mut used) = (0, 0, 0);
    for word in text.split_inclusive(' ') {
        let width = display_width(word);
        if used > 0 && used + width > room {
            rows.push((start, &text[start..at]));
            start = at;
            used = 0;
        }
        for cluster in word.graphemes(true) {
            let width = display_width(cluster);
            if used > 0 && used + width > room {
                rows.push((start, &text[start..at]));
                start = at;
                used = 0;
            }
            at += cluster.len();
            used += width;
        }
    }
    rows.push((start, &text[start..]));
    rows
}
