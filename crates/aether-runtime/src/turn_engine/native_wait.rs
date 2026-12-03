//! A pending MCP reply keeps native background jobs in their owning session.
use std::sync::Arc;

use aether_core::agent::{WaitCondition, WaitOracle};
use aether_core::id::AgentId;
use aether_core::inbox::InboxKind;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{Next, Result, Runtime, Steering, ToolEffects, TurnCtx, record_consumed};
use crate::wait::{NativeEntry, Wakes};

/// How long a Codex wait with no job reported yet holds off deciding, so a
/// command started in the same tool batch can report its start first.
pub(super) const JOB_START_SETTLE: std::time::Duration = std::time::Duration::from_millis(500);

/// Why an unheld `wait_for` ended when no job or deadline did.
const UNHELD_WAKE: &str = "a message arrived or the requested condition was satisfied";

/// What met a held wait's condition: its child finished, its check-in time
/// came first, or (for `ask_user`) a message arrived.
fn held_wake(condition: &WaitCondition, oracle: &crate::wait::RuntimeOracle<'_>) -> String {
    let tasks = condition.task_ids();
    if tasks.is_empty() {
        return "a message arrived".into();
    }
    if tasks.iter().all(|task| oracle.task_is_terminal(*task)) {
        return "the delegated task finished".into();
    }
    debug_assert!(condition.earliest_deadline().is_some(), "{condition:?}");
    "the check-in time came; the delegated task is still running".into()
}

/// A bridge call that ends the turn unless native jobs keep it attached.
pub(super) fn parks_turn(name: &str, input: &Value) -> bool {
    match name {
        "wait_for" | "ask_user" => true,
        "delegate" => input.get("wait").and_then(Value::as_bool) != Some(false),
        _ => false,
    }
}

/// Why the parking call `request` is refused while other calls of its turn
/// are `open`: parking ends the turn, which would leave them without a
/// result. Refused rather than delayed, so the engine finishes them and asks again.
pub(super) fn open_calls_refusal(request: &str, open: &[&str]) -> Option<String> {
    const LISTED: usize = 8;
    if open.is_empty() {
        return None;
    }
    debug_assert!(parks_turn(request, &Value::Null), "{request} never parks");
    let mut names = open
        .iter()
        .take(LISTED)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if open.len() > LISTED {
        names.push_str(", …");
    }
    debug_assert!(!names.is_empty(), "an open call has a tool name");
    Some(format!(
        "{request} refused: {} other tool call(s) from this turn have not returned yet ({names}). \
         It would end your turn and drop them. Wait for their results first, then call \
         {request} again.",
        open.len()
    ))
}

/// A pending native wait calls no model, so its turn's slot goes to the work
/// it waits on, a delegated child included; once the wait is over the turn
/// queues for a slot again, as a resource wait does. `off` says it gave its
/// slot away. A turn that is `ending` needs none back.
pub(super) async fn follow_slot(
    runtime: &Arc<Runtime>,
    agent: AgentId,
    cancel: &CancellationToken,
    (waiting, ending): (bool, bool),
    off: &mut bool,
) {
    if waiting && !*off {
        crate::turn::set_on_provider(runtime, agent, false);
        runtime.notify.notify_one();
        *off = true;
        return;
    }
    if waiting || !*off || ending {
        return;
    }
    *off = false;
    // Stopping the live engine would kill the jobs the wait kept, and going
    // on would break the caps, so the turn queues until a slot or a cancel.
    while let crate::turn::Retake::TimedOut =
        crate::turn::retake_turn_slot(runtime, agent, cancel).await
    {
        tracing::info!(%agent, "still queued for a turn slot after a native wait");
    }
    debug_assert!(!*off, "the slot is taken back or the turn ends");
}

/// An `ask_user` or waiting `delegate` that ran while native jobs did: its
/// reply waits for the answer or the child instead of ending the turn.
struct Held {
    tool: String,
    /// The action's own reply, written for a turn that ends with it.
    content: String,
    /// The `ask_user` question this wait is for, by seq.
    question: Option<u64>,
    /// The inbox seq when it was asked: what came before is not its answer.
    asked_at_inbox: u64,
    /// Jobs that finished while the reply waited, oldest first.
    finished: Vec<String>,
}

/// Why a native wait ended, and whether an urgent inbox item cut it short.
pub(super) struct Woken {
    why: String,
    urgent: bool,
}

impl Woken {
    fn by(why: String) -> Self {
        Self { why, urgent: false }
    }

    /// What holds after queuing for a slot: the `later` look's reason, still
    /// cut short if either look found an urgent item, which may since be past.
    pub(super) fn updated(self, later: Option<Woken>) -> Woken {
        let Some(later) = later else {
            return self;
        };
        debug_assert!(!self.why.is_empty() && !later.why.is_empty());
        Woken {
            why: later.why,
            urgent: self.urgent || later.urgent,
        }
    }
}

/// What a released wait answered: the tool, its input and the reply.
pub(super) type Released = (String, Value, (String, bool));

pub(super) struct NativeWait {
    condition: WaitCondition,
    inbox_cursor: u64,
    input: Value,
    reply: oneshot::Sender<(String, bool)>,
    held: Option<Held>,
    /// Why a `wait_for` already ended (its job or deadline); it is answered
    /// at the driver loop's next pass, once the turn is back on a slot.
    ended: Option<String>,
    published: Published,
}

/// Publishes a pending native wait, so a waiting ancestor hears this agent's
/// question at once and the scheduler can find a wait cycle through it.
struct Published {
    runtime: std::sync::Weak<Runtime>,
    agent: AgentId,
    serial: u64,
}

impl Published {
    fn register(runtime: &Arc<Runtime>, agent: AgentId, entry: NativeEntry) -> Self {
        let serial = runtime.native_waits.lock().register(agent, entry);
        debug_assert!(serial > 0, "serials start at one");
        Self {
            runtime: Arc::downgrade(runtime),
            agent,
            serial,
        }
    }

    /// The wait-cycle notice the scheduler found for this wait.
    fn cycle_notice(&self, runtime: &Runtime) -> Option<String> {
        runtime.native_waits.lock().notice(self.agent, self.serial)
    }

    /// Let the cycle check read the same urgent items as the latest look.
    fn hears_after(&self, runtime: &Runtime, cursor: u64) {
        runtime
            .native_waits
            .lock()
            .hears_after(self.agent, self.serial, cursor);
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.upgrade() {
            runtime.native_waits.lock().remove(self.agent, self.serial);
        }
    }
}

impl NativeWait {
    /// A `wait_for` held while native jobs run: the end of any of them ends
    /// it too, so no wait cycle ever holds it.
    pub(super) fn new(
        runtime: &Arc<Runtime>,
        condition: WaitCondition,
        ctx: &mut TurnCtx,
        reply: oneshot::Sender<(String, bool)>,
        input: Value,
    ) -> Self {
        let wakes = (Wakes::OnAnyItem, true);
        Self::published(runtime, condition, ctx, (reply, input), wakes)
    }

    /// Register a new wait. It replaces any wait an interruption kept for the
    /// turn's end: the agent chose to wait for something else.
    fn published(
        runtime: &Arc<Runtime>,
        condition: WaitCondition,
        ctx: &mut TurnCtx,
        (reply, input): (oneshot::Sender<(String, bool)>, Value),
        (wakes, jobs_running): (Wakes, bool),
    ) -> Self {
        debug_assert!(
            !jobs_running || wakes == Wakes::OnAnyItem,
            "a held wait outlives its jobs"
        );
        ctx.agent.resume_wait = None;
        let entry = NativeEntry {
            condition: condition.clone(),
            inbox_cursor: ctx.agent.inbox_cursor,
            wakes,
            jobs_running,
        };
        Self {
            published: Published::register(runtime, ctx.agent.id, entry),
            condition,
            inbox_cursor: ctx.agent.inbox_cursor,
            input,
            reply,
            held: None,
            ended: None,
        }
    }

    /// Hold the reply `content` of a waiting `delegate`, or of the `ask_user`
    /// that recorded `question`, until `condition`.
    pub(super) fn held(
        runtime: &Arc<Runtime>,
        condition: WaitCondition,
        ctx: &mut TurnCtx,
        reply: oneshot::Sender<(String, bool)>,
        input: Value,
        question: Option<u64>,
        content: String,
    ) -> Result<Self> {
        debug_assert!(
            !condition.task_ids().is_empty() || condition == WaitCondition::Inbox,
            "a held wait waits on a child or an answer: {condition:?}"
        );
        let tool = match question {
            Some(_) => "ask_user",
            None => "delegate",
        };
        let asked_at_inbox = match question {
            Some(_) => latest_inbox_seq(runtime, ctx)?,
            None => ctx.agent.inbox_cursor,
        };
        debug_assert!(
            asked_at_inbox >= ctx.agent.inbox_cursor,
            "the inbox only grows"
        );
        let wakes = (Wakes::Urgently, false);
        let mut wait = Self::published(runtime, condition, ctx, (reply, input), wakes);
        wait.held = Some(Held {
            tool: tool.to_owned(),
            content,
            question,
            asked_at_inbox,
            finished: Vec::new(),
        });
        Ok(wait)
    }

    pub(super) fn is_held(&self) -> bool {
        self.held.is_some()
    }

    /// The harness tool whose reply this wait holds, when it holds one.
    pub(super) fn held_tool(&self) -> Option<&str> {
        self.held.as_ref().map(|held| held.tool.as_str())
    }

    /// Why a call cannot run while this wait is pending: one wait at a time,
    /// and a held wait's task may not be settled under it. A question is never
    /// refused: it is recorded on its own and this wait is kept.
    pub(super) fn refusal(&self, name: &str, input: &Value) -> Option<&'static str> {
        if parks_turn(name, input) && name != "ask_user" {
            return Some("A native background wait is already pending in this session.");
        }
        let settles = matches!(name, "complete_task" | "fail_task");
        (settles && self.is_held()).then_some(
            "An ask_user or delegate wait is still pending in this session: settle the task \
             once it returns.",
        )
    }

    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.condition.earliest_deadline().map(|at| {
            tokio::time::Instant::now()
                + (at - aether_core::time::now()).to_std().unwrap_or_default()
        })
    }

    /// What ended the wait, once something did. Inbox items up to
    /// `handed_up_to` already went to the engine and are no news.
    pub(super) fn ready(
        &self,
        runtime: &Runtime,
        ctx: &TurnCtx,
        handed_up_to: u64,
    ) -> Result<Option<Woken>> {
        if self.reply.is_closed() {
            return Ok(Some(Woken::by("the client went away".into())));
        }
        if let Some(why) = &self.ended {
            return Ok(Some(Woken::by(why.clone())));
        }
        if let Some(notice) = self.published.cycle_notice(runtime) {
            return Ok(Some(Woken::by(notice)));
        }
        match &self.held {
            Some(held) => self.held_ready(runtime, ctx, held, handed_up_to),
            None => self.unheld_ready(runtime, ctx, handed_up_to),
        }
    }

    /// A `wait_for` ends on its condition or on any inbox item.
    fn unheld_ready(
        &self,
        runtime: &Runtime,
        ctx: &TurnCtx,
        handed_up_to: u64,
    ) -> Result<Option<Woken>> {
        debug_assert!(self.held.is_none(), "a wait_for holds no reply");
        let oracle = crate::wait::RuntimeOracle {
            runtime,
            agent: ctx.agent.id,
            inbox_cursor: self.inbox_cursor,
        };
        if self.condition.is_satisfied(&oracle) {
            return Ok(Some(Woken::by(UNHELD_WAKE.to_owned())));
        }
        if !oracle.has_unconsumed_inbox() {
            return Ok(None);
        }
        let urgent = self.interruption(runtime, ctx, handed_up_to)?.is_some();
        Ok(Some(Woken {
            why: UNHELD_WAKE.to_owned(),
            urgent,
        }))
    }

    /// A held wait ends as its parked turn would wake: on its condition, or
    /// on what reaches a waiting agent at once (a person, its parent).
    fn held_ready(
        &self,
        runtime: &Runtime,
        ctx: &TurnCtx,
        held: &Held,
        handed_up_to: u64,
    ) -> Result<Option<Woken>> {
        // A question's wait hears only what came after it was asked.
        let since = self.inbox_cursor.max(held.asked_at_inbox);
        if let Some(seq) = held.question {
            debug_assert_eq!(
                self.condition,
                WaitCondition::Inbox,
                "a held ask waits on Inbox"
            );
            if !crate::commands::question_is_open(runtime.store.as_ref(), ctx.agent.id, seq)? {
                let answered = format!("the operator answered question {seq}");
                return Ok(Some(Woken::by(answered)));
            }
            return Ok(question_heard(runtime, ctx, seq, since)?.map(Woken::by));
        }
        let oracle = crate::wait::RuntimeOracle {
            runtime,
            agent: ctx.agent.id,
            inbox_cursor: since,
        };
        if self.condition.is_satisfied(&oracle) {
            return Ok(Some(Woken::by(held_wake(&self.condition, &oracle))));
        }
        let urgent = self.interruption(runtime, ctx, handed_up_to)?;
        Ok(urgent.map(|why| Woken { why, urgent: true }))
    }

    /// The urgent item that cuts this wait short: news only, after what the
    /// engine was handed. A held wait's cycle check reads the same items.
    fn interruption(
        &self,
        runtime: &Runtime,
        ctx: &TurnCtx,
        handed_up_to: u64,
    ) -> Result<Option<String>> {
        let mut unheard = ctx.agent.clone();
        unheard.inbox_cursor = self.news_after(handed_up_to);
        debug_assert!(
            unheard.inbox_cursor >= self.inbox_cursor,
            "news comes after the wait began"
        );
        if self.held.is_some() {
            self.published.hears_after(runtime, unheard.inbox_cursor);
        }
        crate::scheduler::urgent_inbox(runtime, &unheard, Some(&self.condition))
    }

    /// The inbox seq after which items are news to this wait. A held wait
    /// skips what was handed to the engine; a `wait_for` hears every item.
    fn news_after(&self, handed_up_to: u64) -> u64 {
        match &self.held {
            Some(held) => self.inbox_cursor.max(held.asked_at_inbox).max(handed_up_to),
            None => self.inbox_cursor,
        }
    }

    /// A tracked job finished. A `wait_for` ends on it; a held wait only
    /// records it for its reply.
    pub(super) fn job_finished(&mut self, id: &str) {
        debug_assert!(!id.is_empty());
        match self.held.as_mut() {
            Some(held) => held.finished.push(id.to_owned()),
            None => {
                self.ended
                    .get_or_insert_with(|| format!("native background task {id} finished"));
            }
        }
    }

    /// The `wait_for`'s own deadline passed. A held wait's check-in is part
    /// of its condition instead.
    pub(super) fn deadline_reached(&mut self) {
        debug_assert!(!self.is_held(), "a held wait has no own deadline");
        self.ended
            .get_or_insert_with(|| "the requested deadline was reached".into());
    }

    /// Answer a wait whose condition was met. A held wait hands over the
    /// inbox items that met it, which the engine may have no other way to see.
    /// `woken` is why it ended, as [`Self::ready`] said. An engine that takes
    /// no input mid-turn (`steerable` false) gets what arrived in the reply.
    pub(super) fn release(
        mut self,
        woken: &Woken,
        steerable: bool,
        runtime: &Runtime,
        ctx: &mut TurnCtx,
        steering: &mut Steering,
        effects: &mut ToolEffects,
    ) -> Result<Option<Released>> {
        let what = woken.why.as_str();
        debug_assert!(!what.is_empty(), "a released wait says what ended it");
        // A closed MCP client needs no reply; what arrived stays in the inbox.
        if self.reply.is_closed() {
            return Ok(None);
        }
        let resumes = self.keep_if_interrupted(runtime, ctx, woken.urgent)?;
        // Consuming past a steered item the engine may still refuse would skip
        // it, so while one is unacknowledged what arrived is steered after it.
        let follows = !steering.outstanding.is_empty();
        let pending = if follows || (steerable && self.held.is_none()) {
            None
        } else {
            steering.pending(runtime, ctx)?
        };
        let delivered = pending.as_ref().map(|p| p.message.text());
        let Some(held) = self.held.take() else {
            let unanswered = self.unanswered(runtime, ctx.agent.id, resumes.is_some());
            let notes = [unanswered, resumes];
            let notes = notes.into_iter().flatten().collect::<Vec<_>>().join(" ");
            let finished = self.finish(what, delivered.as_deref(), &notes);
            if finished.is_some()
                && let Some(pending) = pending
            {
                record_consumed(runtime, ctx, pending)?;
            }
            return Ok(finished.map(|(input, reply)| ("wait_for".to_owned(), input, reply)));
        };
        let open = open_questions(runtime, ctx.agent.id)?;
        let still_open: Vec<u64> = effects
            .asked_seqs()
            .into_iter()
            .filter(|seq| open.contains(seq))
            .collect();
        let delivered = (delivered.as_deref(), follows);
        let result = (
            held_reply(what, &held, delivered, &still_open, resumes.as_deref()),
            false,
        );
        if self.reply.send(result.clone()).is_err() {
            return Ok(None);
        }
        effects.questions_answered(|seq| still_open.contains(&seq));
        steering.retry |= follows;
        if let Some(pending) = pending {
            record_consumed(runtime, ctx, pending)?;
        }
        Ok(Some((held.tool, self.input, result)))
    }

    /// Keep this wait for the turn's end when an urgent item ended it early
    /// (`urgent`, as the look said), as the scheduler does for a parked wait.
    fn keep_if_interrupted(
        &self,
        runtime: &Runtime,
        ctx: &mut TurnCtx,
        urgent: bool,
    ) -> Result<Option<String>> {
        let asks = self
            .held
            .as_ref()
            .is_some_and(|held| held.question.is_some());
        // Its job, its deadline or a cycle's notice ended it; a question's
        // wait is over once anything arrives.
        let over = self.ended.is_some() || self.published.cycle_notice(runtime).is_some();
        if !urgent || asks || over || self.condition.involves_approval() {
            return Ok(None);
        }
        debug_assert!(
            self.held.is_none() || !self.condition.task_ids().is_empty(),
            "a held delegate waits on its child: {:?}",
            self.condition
        );
        let reads = (ctx.agent.id, self.inbox_cursor);
        if crate::wait::condition_met(runtime, reads, &self.condition)? {
            return Ok(None);
        }
        debug_assert!(
            ctx.agent.resume_wait.is_none(),
            "this wait replaced a kept one"
        );
        ctx.agent.resume_wait = Some(self.condition.clone());
        ctx.resume_since = self.inbox_cursor;
        Ok(Some(format!(
            "Unless you settle your task or wait for something else, this turn's end returns \
             you to your wait for {}.",
            self.condition.describe()
        )))
    }

    /// The last job finished before the condition: nothing is left to keep
    /// attached, so the held action parks the turn as it would have at once.
    pub(super) fn into_park(self, effects: &mut ToolEffects) -> Option<Released> {
        debug_assert!(effects.next.is_none(), "a held wait's turn has no end yet");
        let held = self.held?;
        effects.next = Some(Next::Waiting(self.condition));
        let result = (
            format!(
                "Native background jobs finished while you waited ({}), and none is left \
                 running, so this wait now ends the turn.\n\n{}",
                held.finished.join(", "),
                held.content
            ),
            false,
        );
        self.reply.send(result.clone()).ok()?;
        Some((held.tool, self.input, result))
    }

    /// Says which awaited senders have not written yet, so a wait that ended
    /// on something else is never read as the answer having arrived.
    fn unanswered(&self, runtime: &Runtime, agent: AgentId, kept: bool) -> Option<String> {
        let oracle = crate::wait::RuntimeOracle {
            runtime,
            agent,
            inbox_cursor: self.inbox_cursor,
        };
        let missing: Vec<String> = self
            .condition
            .message_senders()
            .into_iter()
            .filter(|sender| !oracle.has_unconsumed_message_from(*sender))
            .map(|sender| sender.to_string())
            .collect();
        if missing.is_empty() {
            return None;
        }
        let missing = missing.join(", ");
        // A kept wait goes on by itself: calling wait_for again would replace it.
        if kept {
            return Some(format!("No message from {missing} has arrived yet."));
        }
        Some(format!(
            "No message from {missing} has arrived yet: call wait_for with message_from again \
             to keep waiting for it."
        ))
    }

    /// Answer a `wait_for` with `delivered`, for an engine that cannot be
    /// steered, then `notes`; `None` when the reply could not be sent.
    fn finish(
        self,
        reason: &str,
        delivered: Option<&str>,
        notes: &str,
    ) -> Option<(Value, (String, bool))> {
        debug_assert!(!self.is_held(), "a held wait is released, never finished");
        // A closed MCP client needs no reply; the engine still owns its jobs.
        if self.reply.is_closed() {
            return None;
        }
        let mut text = format!(
            "Wait ended: {reason}. Handle this event now: if a job finished, collect its result using the native tools. The native session and any remaining background jobs are still alive. Do not wait again for the job that just finished."
        );
        if !notes.is_empty() {
            text.push_str(&format!(" {notes}"));
        }
        if let Some(delivered) = delivered {
            text.push_str(&format!("\n\nDelivered with this reply:\n{delivered}"));
        }
        let result = (text, false);
        // Gone since the check above: nothing was delivered, so nothing is consumed.
        if self.reply.send(result.clone()).is_err() {
            return None;
        }
        Some((self.input, result))
    }
}

/// The seqs of `agent`'s questions still waiting for an answer.
fn open_questions(runtime: &Runtime, agent: AgentId) -> Result<Vec<u64>> {
    let open = crate::commands::pending_questions(runtime.store.as_ref(), agent)?;
    Ok(open.iter().map(|asked| asked.seq).collect())
}

/// What woke question `seq`'s wait: an inbox item after `since` that is not
/// a targeted reply to another of the asker's questions.
fn question_heard(
    runtime: &Runtime,
    ctx: &TurnCtx,
    seq: u64,
    since: u64,
) -> Result<Option<String>> {
    let store = runtime.store.as_ref();
    // Inbox first: a reply commits with its answer events, so each item in
    // this snapshot is classified by the events read after it.
    let items = store.inbox(ctx.agent.id, since)?;
    if items.is_empty() {
        return Ok(None);
    }
    debug_assert!(
        items.iter().all(|item| item.seq > since),
        "inbox reads after the cursor"
    );
    let others = crate::commands::replies_to_others(store, ctx.agent.id, seq)?;
    let heard = items.iter().any(|item| match &item.kind {
        InboxKind::Message { message_id, .. } => !others.contains(message_id),
        _ => true,
    });
    Ok(heard.then(|| "a message arrived".to_owned()))
}

/// The newest inbox item's seq, or the cursor when nothing is unconsumed.
fn latest_inbox_seq(runtime: &Runtime, ctx: &TurnCtx) -> Result<u64> {
    let cursor = ctx.agent.inbox_cursor;
    let items = runtime.store.inbox(ctx.agent.id, cursor)?;
    debug_assert!(
        items.iter().all(|item| item.seq > cursor),
        "inbox reads after the cursor"
    );
    Ok(items.last().map_or(cursor, |item| item.seq))
}

/// A held action's reply once its wait ended: why, the jobs finished meanwhile,
/// what arrived, the wait it `resumes`, open questions, then its own reply.
fn held_reply(
    what: &str,
    held: &Held,
    (delivered, follows): (Option<&str>, bool),
    still_open: &[u64],
    resumes: Option<&str>,
) -> String {
    debug_assert!(!(follows && delivered.is_some()), "delivered twice");
    let mut note = format!("Wait ended: {what}.");
    if !held.finished.is_empty() {
        note.push_str(&format!(
            " Native background jobs that finished meanwhile: {}.",
            held.finished.join(", ")
        ));
    }
    note.push_str(
        " The native session and its remaining background jobs are still alive: continue the turn.",
    );
    if let Some(text) = delivered {
        note.push_str(&format!("\n\nDelivered with this reply:\n{text}"));
    }
    if follows {
        note.push_str(" What arrived follows as your next input.");
    }
    if let Some(resumes) = resumes {
        note.push_str(&format!("\n\n{resumes}"));
    }
    if !still_open.is_empty() {
        let seqs: Vec<String> = still_open.iter().map(u64::to_string).collect();
        note.push_str(&format!(
            "\n\nStill waiting for the operator's answer: question {}. Nothing that arrived \
             answers it; wait_for to hear its answer.",
            seqs.join(", question ")
        ));
    }
    // The action's structured payload stays the reply's last line.
    format!("{note}\n\n{}", crate::turn::unparked_reply(&held.content))
}
