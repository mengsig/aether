use std::collections::{BTreeMap, HashMap};
use std::ops::Bound::{Excluded, Unbounded};

use aether_core::id::AgentId;

use super::{Mark, Unseen, View};
use crate::app::transcript::{
    AgentTranscript, Cell, CellChange, CellId, CellRevision, TranscriptEpoch,
};
use crate::view_modes::Category;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Order {
    Committed(u64, u64),
    Active,
    Pending(CellId),
}

impl Order {
    fn of(live: &AgentTranscript, id: CellId) -> Option<Self> {
        if let Some((append, before)) = live.committed_order(id) {
            return Some(Self::Committed(append, before));
        }
        if live.active.as_ref().is_some_and(|cell| cell.id == id) {
            return Some(Self::Active);
        }
        live.pending_messages
            .contains_key(&id)
            .then_some(Self::Pending(id))
    }
}

#[derive(Debug, Clone, Copy)]
struct VisibleCell {
    id: CellId,
    failed: bool,
    counts: bool,
}

impl VisibleCell {
    fn new(cell: &Cell, view: View<'_>) -> Self {
        Self {
            id: cell.id,
            failed: view.policy.failed_tool_line(&cell.model),
            counts: view.counts(&cell.model),
        }
    }
}

/// The selected live transcript's visible neighbors and unseen cells.
#[derive(Debug, Default)]
pub(super) struct Projection {
    source: Option<(AgentId, TranscriptEpoch, CellId)>,
    categories: Option<Vec<Category>>,
    named: bool,
    details: bool,
    revision: u64,
    active: Option<(CellId, CellRevision)>,
    locations: HashMap<CellId, Order>,
    visible: BTreeMap<Order, VisibleCell>,
    unseen: BTreeMap<Order, CellId>,
    #[cfg(test)]
    pub(super) visited: usize,
}

impl Projection {
    pub(super) fn clear_unseen(&mut self) {
        self.unseen.clear();
    }

    pub(super) fn unseen(&self) -> Option<Unseen> {
        let (_, &id) = self.unseen.first_key_value()?;
        Some(Unseen {
            first: Some(id),
            count: self.unseen.len(),
        })
    }

    pub(super) fn refresh(
        &mut self,
        agent: AgentId,
        live: &AgentTranscript,
        view: View<'_>,
        mark: &Mark,
    ) {
        let source = (agent, live.epoch, live.id_floor);
        let categories = view
            .policy
            .definition
            .map(|definition| definition.show.as_slice());
        let active = live.active.as_ref().map(|cell| (cell.id, cell.revision));
        if self.source == Some(source)
            && self.categories.as_deref() == categories
            && self.named == view.named
            && self.details == view.details
            && let Some(changes) = live.changes_after(self.revision)
            && changes.clone().all(|change| change != CellChange::Reset)
        {
            self.apply(live, view, mark, changes, active);
        } else {
            self.rebuild(live, view, mark);
            self.source = Some(source);
            self.categories = categories.map(<[Category]>::to_vec);
            self.named = view.named;
            self.details = view.details;
        }
        self.revision = live.committed_revision();
        self.active = active;
        debug_assert_eq!(self.locations.len(), self.visible.len());
        debug_assert!(self.unseen.len() <= self.visible.len());
    }

    fn apply(
        &mut self,
        live: &AgentTranscript,
        view: View<'_>,
        mark: &Mark,
        changes: impl Iterator<Item = CellChange>,
        active: Option<(CellId, CellRevision)>,
    ) {
        if self.active != active {
            let prior = self.active.map(|(id, _)| id);
            let next = active.map(|(id, _)| id);
            if let Some(id) = prior.filter(|id| Some(*id) != next) {
                self.sync(live, view, mark, id);
            }
            if let Some(id) = next {
                self.sync(live, view, mark, id);
            }
        }
        for change in changes {
            match change {
                CellChange::Cell(id) | CellChange::Splice(id) => self.sync(live, view, mark, id),
                CellChange::Reset => unreachable!("projection resets require a rebuild"),
            }
        }
    }

    fn rebuild(&mut self, live: &AgentTranscript, view: View<'_>, mark: &Mark) {
        self.visible.clear();
        self.locations.clear();
        self.unseen.clear();
        let mut prev_failed = false;
        let mut prev_order = None;
        for cell in live.presentation_cells(view.named) {
            #[cfg(test)]
            {
                self.visited += 1;
            }
            if !view.policy.shows(&cell.model) {
                continue;
            }
            let order = Order::of(live, cell.id);
            debug_assert!(order.is_some(), "a displayed cell has an order");
            let Some(order) = order else { continue };
            debug_assert!(prev_order.is_none_or(|prior| prior < order));
            let next = VisibleCell::new(cell, view);
            self.locations.insert(next.id, order);
            self.visible.insert(order, next);
            self.recount(order, next, mark, prev_failed);
            prev_failed = next.failed;
            prev_order = Some(order);
        }
    }

    fn sync(&mut self, live: &AgentTranscript, view: View<'_>, mark: &Mark, id: CellId) {
        #[cfg(test)]
        {
            self.visited += 1;
        }
        let next = live
            .cell(id)
            .filter(|cell| view.shows(live, cell))
            .and_then(|cell| Some((Order::of(live, id)?, VisibleCell::new(cell, view))));
        let prior = self.locations.get(&id).copied();
        if let Some(order) = prior.filter(|order| Some(*order) != next.map(|(order, _)| order)) {
            let removed = self.visible.remove(&order);
            debug_assert_eq!(removed.map(|cell| cell.id), Some(id));
            self.locations.remove(&id);
            self.unseen.remove(&order);
            self.recount_successor(order, mark, self.previous_failed(order));
        }
        if let Some((order, cell)) = next {
            let replaced = self.visible.insert(order, cell).map(|cell| cell.id);
            debug_assert!(replaced.is_none_or(|replaced| replaced == id));
            self.locations.insert(id, order);
            self.recount(order, cell, mark, self.previous_failed(order));
            self.recount_successor(order, mark, cell.failed);
        }
    }

    fn previous_failed(&self, order: Order) -> bool {
        self.visible
            .range(..order)
            .next_back()
            .is_some_and(|(_, cell)| cell.failed)
    }

    // A visibility or failure change can only affect folding of the next visible cell.
    fn recount_successor(&mut self, order: Order, mark: &Mark, prev_failed: bool) {
        if let Some((&next, &cell)) = self.visible.range((Excluded(order), Unbounded)).next() {
            self.recount(next, cell, mark, prev_failed);
        }
    }

    fn recount(&mut self, order: Order, cell: VisibleCell, mark: &Mark, prev_failed: bool) {
        if cell.counts && mark.is_new(cell.id) && !(cell.failed && prev_failed) {
            self.unseen.insert(order, cell.id);
        } else {
            self.unseen.remove(&order);
        }
    }
}
