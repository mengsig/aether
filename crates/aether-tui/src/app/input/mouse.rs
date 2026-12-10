//! Mouse input uses the geometry of the last painted frame.

use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::app::board::BoardFocus;
use crate::app::transcript::ScrollIntent;
use crate::app::{App, Effect};
use crate::prefs::MouseMode;
use crate::ui::selection::{self, Pane, Selection};
use crate::ui::transcript::ViewCache;

const WHEEL_LINES: u16 = 3;
/// A second press within this long and one cell of the first selects a line.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

impl App {
    pub fn dispatch_mouse(&mut self, mouse: MouseEvent, cache: &mut ViewCache) -> Vec<Effect> {
        let mut effects = self.type_held_keys();
        effects.extend(self.dispatch_mouse_at(mouse, cache, Instant::now()));
        effects
    }

    /// `dispatch_mouse` with the time of the event, so tests control the clock.
    pub(crate) fn dispatch_mouse_at(
        &mut self,
        mouse: MouseEvent,
        cache: &mut ViewCache,
        now: Instant,
    ) -> Vec<Effect> {
        if self.mouse == MouseMode::Off || mouse.modifiers.contains(KeyModifiers::SHIFT) {
            return Vec::new();
        }
        // Clicks and drags are hit-tested against the frame as painted, so only a
        // wheel outside a drag counts as input: dropping the divider shifts rows.
        let dragging = cache.mouse.selection.as_ref().is_some_and(|s| s.dragging);
        if !dragging
            && matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            self.note_mouse_input();
        }
        if self.viewer.open && cache.viewer_area.contains((mouse.column, mouse.row).into()) {
            self.viewer_mouse(mouse);
            cache.pending_file_hit = None;
            cache.mouse.clear_selection();
            return Vec::new();
        }
        selection::validate(self, cache);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let pane = cache
                    .mouse
                    .selection
                    .as_ref()
                    .filter(|s| s.dragging)
                    .map(|s| s.pane)
                    .or_else(|| cache.regions.hit(mouse.column, mouse.row));
                let up = mouse.kind == MouseEventKind::ScrollUp;
                let effects = self.mouse_scroll(pane, up, cache);
                if let Some(s) = cache.mouse.selection.as_mut().filter(|s| s.dragging) {
                    s.moved = true;
                    cache.mouse.extend_after_scroll = true;
                }
                return effects;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let double = cache.mouse.last_down.take().is_some_and(|(at, x, y)| {
                    now.saturating_duration_since(at) <= DOUBLE_CLICK
                        && x.abs_diff(mouse.column) <= 1
                        && y.abs_diff(mouse.row) <= 1
                });
                // A double click does not start a triple.
                if !double {
                    cache.mouse.last_down = Some((now, mouse.column, mouse.row));
                }
                cache.pending_file_hit = if !self.bottom_covered()
                    && cache.regions.hit(mouse.column, mouse.row) == Some(Pane::Transcript)
                {
                    pressed_file_hit(&cache.file_hits, mouse.column, mouse.row)
                        .map(|h| (self.selected, h))
                } else {
                    None
                };
                cache.mouse.clear_selection();
                self.dirty = true;
                let Some(pane) = cache.regions.hit(mouse.column, mouse.row) else {
                    return Vec::new();
                };
                if pane == Pane::Board && cache.board.rendered_revision != self.board.revision {
                    self.flash("agents board changed; click the row again");
                    return Vec::new();
                }
                if matches!(pane, Pane::Transcript | Pane::Composer) {
                    self.leave_board();
                    self.bottom.view_stack.clear();
                    self.bottom.popup = None;
                    self.bottom.shortcuts = false;
                    self.bottom.find = None;
                }
                if pane == Pane::View {
                    return Vec::new();
                }
                if pane == Pane::Board
                    && cache
                        .board
                        .tree_area
                        .contains((mouse.column, mouse.row).into())
                {
                    cache.mouse.pending_board_click = crate::ui::board::tree::agent_at(
                        &self.board.model,
                        cache.board.tree_offset,
                        usize::from(mouse.row - cache.board.tree_area.y),
                    );
                }
                let Some(point) = selection::point(self, cache, pane, mouse.column, mouse.row)
                else {
                    return Vec::new();
                };
                if pane == Pane::Transcript {
                    self.viewer.source_cell = Some((self.selected, point.cell));
                }
                let excerpt = if pane == Pane::Transcript {
                    selection::pinned_excerpt(self, cache, point, mouse.row)
                } else {
                    None
                };
                cache.mouse.selection = Some(Selection {
                    pane,
                    rect: cache.regions.rect(pane),
                    agent: self.selected,
                    start: point,
                    end: point,
                    start_excerpt: excerpt,
                    end_excerpt: None,
                    dragging: true,
                    moved: false,
                    line: None,
                    pointer: mouse,
                    rows: Vec::new(),
                    epoch: self
                        .selected
                        .and_then(|id| self.transcripts.get(&id))
                        .map(|t| t.epoch)
                        .unwrap_or_default(),
                    input_revision: self.input.revision,
                    board_revision: self.board.revision,
                    details: self.details,
                });
                // Links and board rows keep their click; elsewhere a line is selected
                // and copied when the button is released.
                if double
                    && cache.pending_file_hit.is_none()
                    && matches!(pane, Pane::Transcript | Pane::Composer)
                {
                    self.select_line(cache, point);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // A press that became a drag is no first click.
                cache.mouse.last_down = None;
                cache.pending_file_hit = None;
                self.extend_mouse(mouse, cache);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if cache.mouse.selection.as_ref().is_some_and(|s| s.dragging) {
                    self.extend_mouse(mouse, cache);
                }
                let moved = cache.mouse.selection.as_ref().is_some_and(|s| s.moved);
                if let Some(s) = cache.mouse.selection.as_mut() {
                    s.dragging = false;
                }
                self.dirty = true;
                if moved {
                    cache.pending_file_hit = None;
                    cache.mouse.pending_board_click = None;
                    return match selection::extract(self, cache) {
                        Ok(text) if !text.is_empty() => vec![Effect::Copy(text)],
                        Ok(_) => Vec::new(),
                        Err(error) => {
                            self.flash_error(error);
                            Vec::new()
                        }
                    };
                }
                cache.mouse.selection = None;
                if let Some((agent, hit)) = cache.pending_file_hit.take()
                    && agent == self.selected
                    && hit.area.contains((mouse.column, mouse.row).into())
                    && cache.file_hits.iter().any(|h| {
                        h.cell == hit.cell
                            && h.reference.target == hit.reference.target
                            && h.area == hit.area
                    })
                {
                    return self.open_reference(hit.reference);
                }
                if let Some(agent) = cache.mouse.pending_board_click.take() {
                    // Like Ctrl+G: an open view or popup keeps the keys and the selection.
                    if self.bottom_covered() {
                        self.flash_close_first("click the agent");
                        return Vec::new();
                    }
                    self.board.cursor = Some(agent);
                    self.board.focus = BoardFocus::Board;
                    return self.select(agent);
                }
            }
            MouseEventKind::Down(_) => {
                cache.mouse.last_down = None;
                self.dirty |= cache.mouse.selection.take().is_some();
                cache.mouse.pending_board_click = None;
                cache.pending_file_hit = None;
            }
            _ => {}
        }
        Vec::new()
    }

    /// Widen the fresh selection at `point` to the source line under it and keep
    /// that line's text to copy; a gap row or an empty draft stays a click.
    fn select_line(&self, cache: &mut ViewCache, point: selection::TextPoint) {
        let Some(s) = cache.mouse.selection.as_ref() else {
            return;
        };
        let line = match (s.pane, s.start_excerpt.as_deref()) {
            // The pinned prompt row copies the excerpt it shows, as a drag over it does.
            (Pane::Transcript, Some(pinned)) => {
                Some((point.row, point.row, pinned.trim_end().to_owned()))
            }
            (Pane::Transcript, None) => crate::ui::transcript::line_at(self, cache, point),
            (Pane::Composer, _) => self.composer_line(cache, point.row),
            _ => None,
        };
        let (Some((first, last, text)), Some(s)) = (line, cache.mouse.selection.as_mut()) else {
            return;
        };
        debug_assert!(first <= point.row && point.row <= last);
        let column = s.rect.width.saturating_sub(1);
        s.start = selection::TextPoint {
            row: first,
            column: 0,
            ..point
        };
        s.end = selection::TextPoint {
            row: last,
            column,
            ..point
        };
        s.start_excerpt = None;
        s.end_excerpt = None;
        s.line = Some(text);
        s.dragging = false;
        s.moved = true;
    }

    /// The visible composer rows of the draft line under screen row `row`, and
    /// the whole line, rows scrolled out of view included.
    fn composer_line(&self, cache: &ViewCache, row: usize) -> Option<(usize, usize, String)> {
        let text = &self.input.text;
        // An empty draft paints the placeholder, which is not text to copy.
        if text.is_empty() {
            return None;
        }
        let rows = &cache.composer.rows;
        let scroll = cache.composer.scroll;
        let range = rows.get(scroll + row)?.range();
        let from = text
            .get(..range.start)
            .and_then(|t| t.rfind('\n'))
            .map_or(0, |i| i + 1);
        let to = text
            .get(range.end..)
            .and_then(|t| t.find('\n'))
            .map_or(text.len(), |i| range.end + i);
        debug_assert!(from <= range.start && range.end <= to);
        let inside = |i: usize| {
            rows.get(i).is_some_and(|r| {
                let r = r.range();
                r.start >= from && r.end <= to
            })
        };
        let height = usize::from(cache.regions.composer.height);
        let (mut first, mut last) = (row, row);
        while first > 0 && inside(scroll + first - 1) {
            first -= 1;
        }
        while last + 1 < height && inside(scroll + last + 1) {
            last += 1;
        }
        Some((first, last, text.get(from..to)?.trim_end().to_owned()))
    }

    fn extend_mouse(&mut self, mouse: MouseEvent, cache: &mut ViewCache) {
        let Some(s) = cache.mouse.selection.as_ref().filter(|s| s.dragging) else {
            return;
        };
        let pane = s.pane;
        let rect = s.rect;
        let start = s.start;
        if let Some(end) = selection::point(self, cache, pane, mouse.column, mouse.row) {
            let excerpt = if pane == Pane::Transcript {
                selection::pinned_excerpt(self, cache, end, mouse.row)
            } else {
                None
            };
            if let Some(s) = cache.mouse.selection.as_mut() {
                s.end = end;
                s.end_excerpt = excerpt;
                s.moved |=
                    end != start || mouse.column != s.pointer.column || mouse.row != s.pointer.row;
                s.pointer = mouse;
            }
        }
        if mouse.kind == MouseEventKind::Drag(MouseButton::Left)
            && pane == Pane::Transcript
            && (mouse.row <= rect.y || mouse.row >= rect.bottom())
        {
            let effects = self.mouse_scroll(Some(pane), mouse.row <= rect.y, cache);
            debug_assert!(effects.is_empty());
            cache.mouse.extend_after_scroll = true;
        }
        self.dirty = true;
    }

    fn mouse_scroll(&mut self, pane: Option<Pane>, up: bool, cache: &mut ViewCache) -> Vec<Effect> {
        match pane {
            Some(Pane::Transcript) => {
                if let Some(agent) = self.selected {
                    self.scroll_log.push(
                        agent,
                        if up {
                            ScrollIntent::LineUp(WHEEL_LINES)
                        } else {
                            ScrollIntent::LineDown(WHEEL_LINES)
                        },
                    );
                    self.dirty = true;
                }
            }
            Some(Pane::Board) => {
                cache.board.wheel_delta =
                    cache
                        .board
                        .wheel_delta
                        .saturating_add(if up { -3 } else { 3 });
                self.dirty = true;
            }
            Some(Pane::View) => {
                let mut effects = Vec::new();
                for _ in 0..WHEEL_LINES {
                    let Some(mut view) = self.bottom.view_stack.pop() else {
                        if self.bottom.popup.is_none() && self.bottom.shortcuts {
                            self.shortcuts_wheel(up);
                        } else {
                            self.popup_wheel(up);
                        }
                        continue;
                    };
                    let outcome = view.wheel(up, self);
                    self.dirty = true;
                    match outcome {
                        crate::ui::bottom::ViewOutcome::Ignored
                        | crate::ui::bottom::ViewOutcome::Consumed => self.bottom.push_view(view),
                        crate::ui::bottom::ViewOutcome::Act(actions) => {
                            self.bottom.push_view(view);
                            effects.extend(self.apply_view_actions(actions));
                        }
                        crate::ui::bottom::ViewOutcome::Close(actions) => {
                            effects.extend(self.apply_view_actions(actions));
                            break;
                        }
                    }
                }
                return effects;
            }
            _ => {}
        }
        Vec::new()
    }
}

/// The hit a press opens: a sent image's whole line beats any file or other image line
/// quoted inside it, measured case-folded as matched; otherwise the longest target wins.
fn pressed_file_hit(
    hits: &[crate::viewer::Hit],
    column: u16,
    row: u16,
) -> Option<crate::viewer::Hit> {
    let rank = |hit: &crate::viewer::Hit| {
        let image = crate::viewer::sent_images::is_sent_image(&hit.reference.target);
        let reach = if image {
            crate::ui::bottom::find::fold(&hit.reference.label).len()
        } else {
            hit.reference.target.len()
        };
        (image, reach)
    };
    let pressed = hits
        .iter()
        .filter(|hit| hit.area.contains((column, row).into()))
        .max_by_key(|hit| rank(hit))?;
    debug_assert!(
        !pressed.reference.target.is_empty(),
        "a hit names what it opens"
    );
    Some(pressed.clone())
}
