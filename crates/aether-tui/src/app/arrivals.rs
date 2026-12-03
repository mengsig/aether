//! Entries that arrived while the operator was not interacting: the `N new`
//! divider before the first unseen cell and the `N new ↓` footer chip.
//!
//! The operator "has seen" a transcript as it stood at their last input (key,
//! paste, wheel or send): every id it had minted, less the pending messages
//! the view hid. A cell the view shows now that is newer, or was hidden then,
//! is unseen; the next input clears them. Ids are compared, never positions:
//! an approval record is inserted above older cells and a promoted message
//! keeps its id, so display order says nothing about age.

mod projection;

use std::collections::{HashMap, HashSet};

use aether_core::id::AgentId;

use super::App;
use super::transcript::{AgentTranscript, Cell, CellId, CellModel, TranscriptEpoch, UserFrom};
use crate::view_modes::{Category, Policy};
use projection::Projection;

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
    epoch: TranscriptEpoch,
    /// The live transcript's rebuild boundary: a rebuild re-mints every id.
    floor: CellId,
    /// The newest id the live transcript had minted.
    seen: CellId,
    /// Pending messages at or below `seen` the view hid.
    hidden: HashSet<CellId>,
    /// The committed revision and pending filter `hidden` was taken under.
    revision: u64,
    named: bool,
    categories: Option<Vec<Category>>,
}

impl Mark {
    fn is_new(&self, id: CellId) -> bool {
        id > self.seen || self.hidden.contains(&id)
    }

    /// A rebase would rebuild this mark unchanged: nothing was minted,
    /// committed or refiltered since it was taken.
    fn is_current(&self, live: &AgentTranscript, view: View<'_>) -> bool {
        self.epoch == live.epoch
            && self.floor == live.id_floor
            && self.seen == live.last_cell_id()
            && self.revision == live.committed_revision()
            && self.named == view.named
            && self.categories.as_deref() == view.categories()
    }
}

#[derive(Debug, Default)]
pub struct Arrivals {
    marks: HashMap<AgentId, Mark>,
    projection: Projection,
    current: Option<(AgentId, Unseen)>,
    /// Marks rebuilt so far.
    #[cfg(test)]
    pub(in crate::app) rebases: usize,
}

/// Which cells a transcript's view shows.
#[derive(Clone, Copy)]
struct View<'a> {
    policy: Policy<'a>,
    /// Named-only cells and pending messages show.
    named: bool,
    details: bool,
}

impl View<'_> {
    fn of(app: &App, agent: AgentId) -> View<'_> {
        let policy = app.policy(Some(agent));
        let named = policy.definition.is_some() || app.details && app.view_mode != "standard";
        View {
            policy,
            named,
            details: app.details,
        }
    }

    fn categories(&self) -> Option<&[Category]> {
        self.policy
            .definition
            .map(|definition| definition.show.as_slice())
    }

    fn shows_pending(&self, cell: &Cell) -> bool {
        self.named && self.policy.shows(&cell.model)
    }

    fn shows(&self, transcript: &AgentTranscript, cell: &Cell) -> bool {
        (self.named
            || !transcript.named_only.contains(&cell.id)
                && !transcript.pending_messages.contains_key(&cell.id))
            && self.policy.shows(&cell.model)
    }

    fn counts(&self, model: &CellModel) -> bool {
        match model {
            CellModel::User {
                from: UserFrom::Operator,
                ..
            }
            | CellModel::Separator { .. } => false,
            CellModel::Reasoning { .. } => self.details,
            _ => true,
        }
    }
}

impl Arrivals {
    /// The unseen cells `agent`'s view shows, as of the last event.
    pub fn unseen(&self, agent: AgentId) -> Option<Unseen> {
        self.current
            .filter(|(selected, _)| *selected == agent)
            .map(|(_, unseen)| unseen)
    }

    /// Everything the live transcript holds is seen.
    fn rebase(&mut self, agent: AgentId, live: &AgentTranscript, view: View<'_>) {
        let hidden = live
            .pending_messages
            .values()
            .filter(|cell| !view.shows_pending(cell))
            .map(|cell| cell.id)
            .collect();
        let mark = Mark {
            epoch: live.epoch,
            floor: live.id_floor,
            seen: live.last_cell_id(),
            hidden,
            revision: live.committed_revision(),
            named: view.named,
            categories: view.categories().map(<[Category]>::to_vec),
        };
        debug_assert!(mark.is_current(live, view));
        self.marks.insert(agent, mark);
        self.projection.clear_unseen();
        #[cfg(test)]
        {
            self.rebases += 1;
        }
    }

    fn compute(
        &mut self,
        agent: AgentId,
        transcript: &AgentTranscript,
        view: View<'_>,
        interacted: bool,
    ) -> Option<Unseen> {
        let live = transcript.live_state();
        // A transcript seen for the first time or rebuilt from a replay holds
        // nothing that arrived since the operator last looked; input on an
        // unchanged one leaves its mark as it was.
        let mark = self.marks.get(&agent);
        let replaced =
            mark.is_none_or(|mark| mark.epoch != live.epoch || mark.floor != live.id_floor);
        if replaced || interacted && mark.is_some_and(|mark| !mark.is_current(live, view)) {
            self.rebase(agent, live, view);
        }
        let mark = self.marks.get(&agent)?;
        self.projection.refresh(agent, live, view, mark);
        debug_assert!(
            !interacted || self.projection.unseen().is_none(),
            "input has seen everything the transcript shows"
        );
        let mut unseen = self.projection.unseen()?;
        // An older window shows other cells, under ids of its own.
        if transcript.live.is_some() {
            unseen.first = None;
        }
        Some(unseen)
    }

    /// The first unseen cell `view` shows of `live` and how many it shows;
    /// a failed tool line folded into the one above it is not counted.
    #[cfg(test)]
    fn scan(live: &AgentTranscript, view: View<'_>, mark: &Mark) -> (Option<CellId>, usize) {
        let mut first = None;
        let mut count = 0;
        let mut prev_failed = false;
        for cell in live
            .presentation_cells(view.named)
            .filter(|cell| view.policy.shows(&cell.model))
        {
            let failed = view.policy.failed_tool_line(&cell.model);
            let folded = failed && prev_failed;
            prev_failed = failed;
            if !folded && mark.is_new(cell.id) && view.counts(&cell.model) {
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
            let unseen = arrivals.compute(agent, transcript, view, interacted)?;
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
mod incremental_tests;
#[cfg(test)]
mod tests;
