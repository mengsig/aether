//! Entries that arrived while the operator was not interacting: the `N new`
//! divider before the first unseen cell and the `N new ↓` footer chip.
//!
//! The operator "has seen" a transcript as it stood at their last input (key,
//! paste, wheel or send): every id it had minted, less the pending messages
//! the view hid. A cell the view shows now that is newer, or was hidden then,
//! is unseen; the next input clears them. Ids are compared, never positions:
//! an approval record is inserted above older cells and a promoted message
//! keeps its id, so display order says nothing about age.

use std::collections::{HashMap, HashSet};

use aether_core::id::AgentId;

use super::App;
use super::transcript::{AgentTranscript, Cell, CellId, CellModel, UserFrom};
use crate::view_modes::Policy;

/// The unseen cells the selected transcript shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unseen {
    /// The first of them, where the divider goes; `None` while an older
    /// history window is shown and the arrivals lie below it.
    pub first: Option<CellId>,
    pub count: usize,
}

/// What the operator had seen of one live transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mark {
    /// The live transcript's rebuild boundary: a rebuild re-mints every id.
    floor: CellId,
    /// The newest id the live transcript had minted.
    seen: CellId,
    /// Pending messages at or below `seen` the view hid.
    hidden: HashSet<CellId>,
}

impl Mark {
    fn is_new(&self, id: CellId) -> bool {
        id > self.seen || self.hidden.contains(&id)
    }
}

#[derive(Debug, Default)]
pub struct Arrivals {
    marks: HashMap<AgentId, Mark>,
    /// The selected transcript's unseen cells, computed once per event.
    current: Option<(AgentId, Unseen)>,
}

/// Which cells a transcript's view shows.
#[derive(Clone, Copy)]
struct View<'a> {
    policy: Policy<'a>,
    /// Named-only cells and pending messages show.
    named: bool,
}

impl View<'_> {
    fn of(app: &App, agent: AgentId) -> View<'_> {
        let policy = app.policy(Some(agent));
        let named = policy.definition.is_some() || app.details && app.view_mode != "standard";
        View { policy, named }
    }

    fn shows_pending(&self, cell: &Cell) -> bool {
        self.named && self.policy.shows(&cell.model)
    }

    /// The cells shown, committed, then the live one, then pending, in
    /// display order.
    fn cells<'t>(&self, transcript: &'t AgentTranscript) -> impl Iterator<Item = &'t Cell> {
        let named = self.named;
        let committed = transcript
            .all_cells()
            .filter(move |cell| named || !transcript.named_only.contains(&cell.id));
        let pending = transcript.pending_messages.values().filter(move |_| named);
        let policy = self.policy;
        committed
            .chain(pending)
            .filter(move |cell| policy.shows(&cell.model))
    }
}

impl Arrivals {
    /// The unseen cells `agent`'s view shows, as of the last event.
    pub fn unseen(&self, agent: AgentId) -> Option<Unseen> {
        self.current
            .filter(|(selected, _)| *selected == agent)
            .map(|(_, unseen)| unseen)
    }

    /// What the operator's own message or a turn boundary adds is no news.
    fn counts(model: &CellModel) -> bool {
        !matches!(
            model,
            CellModel::User {
                from: UserFrom::Operator,
                ..
            } | CellModel::Separator { .. }
        )
    }

    /// Everything the live transcript holds is seen.
    fn rebase(&mut self, agent: AgentId, transcript: &AgentTranscript, view: View<'_>) {
        let live = transcript.live_state();
        let hidden = live
            .pending_messages
            .values()
            .filter(|cell| !view.shows_pending(cell))
            .map(|cell| cell.id)
            .collect();
        let mark = Mark {
            floor: live.id_floor,
            seen: live.last_cell_id(),
            hidden,
        };
        self.marks.insert(agent, mark);
    }

    fn compute(
        &mut self,
        agent: AgentId,
        transcript: &AgentTranscript,
        view: View<'_>,
    ) -> Option<Unseen> {
        let live = transcript.live_state();
        // A transcript seen for the first time or rebuilt from a replay holds
        // nothing that arrived since the operator last looked.
        if self
            .marks
            .get(&agent)
            .is_none_or(|mark| mark.floor != live.id_floor)
        {
            self.rebase(agent, transcript, view);
        }
        let mark = self.marks.get(&agent)?;
        let revealed = |id: &CellId| {
            live.position(*id).is_some() || view.named && live.pending_messages.contains_key(id)
        };
        if live.last_cell_id() <= mark.seen && !mark.hidden.iter().any(revealed) {
            return None;
        }
        let (first, count) = Self::scan(live, view, mark);
        if count == 0 {
            return None;
        }
        // An older window shows other cells, under ids of its own.
        let first = first.filter(|_| transcript.live.is_none());
        Some(Unseen { first, count })
    }

    /// The first unseen cell `view` shows of `live` and how many it shows;
    /// a failed tool line folded into the one above it is not counted.
    fn scan(live: &AgentTranscript, view: View<'_>, mark: &Mark) -> (Option<CellId>, usize) {
        let mut first = None;
        let mut count = 0;
        let mut prev_failed = false;
        for cell in view.cells(live) {
            let failed = view.policy.failed_tool_line(&cell.model);
            let folded = failed && prev_failed;
            prev_failed = failed;
            if !folded && mark.is_new(cell.id) && Self::counts(&cell.model) {
                first.get_or_insert(cell.id);
                count += 1;
            }
        }
        (first, count)
    }
}

impl App {
    /// After an event: the selected transcript's new cells are unseen, unless
    /// the event was the operator's own input, which has seen them all.
    pub(super) fn track_arrivals(&mut self, interacted: bool) {
        let mut arrivals = std::mem::take(&mut self.arrivals);
        arrivals.current = self.selected.and_then(|agent| {
            let transcript = self.transcripts.get(&agent).filter(|t| t.loaded)?;
            let view = View::of(self, agent);
            if interacted {
                arrivals.rebase(agent, transcript, view);
            }
            let unseen = arrivals.compute(agent, transcript, view)?;
            Some((agent, unseen))
        });
        self.arrivals = arrivals;
    }

    /// Mouse input arrives outside the reducer, so it asks for its own frame
    /// when it clears what was unseen.
    pub(crate) fn note_mouse_input(&mut self) {
        let before = self.arrivals.current;
        self.track_arrivals(true);
        if self.arrivals.current != before {
            self.dirty = true;
        }
    }
}

#[cfg(test)]
mod tests;
