//! Deliver Aether state as native user input without replacing native instructions.

use std::collections::BTreeMap;

use aether_core::agent::EngineSentLayers;
use aether_core::model::Message;
use aether_core::snapshot::{InvocationSnapshot, LayerKind, LayerPlacement};

/// Which state the native session already holds and how to fence new input.
#[derive(Debug)]
pub struct HoistPlan<'a> {
    /// Digests of the layers the engine's retained session was already sent,
    /// or `None` for a session that retains nothing (a fresh one, or one the
    /// engine replaced). A layer whose digest is unchanged is not sent again.
    pub retained: Option<&'a BTreeMap<LayerKind, String>>,
    /// Varies per turn, so a message, file or tool result written before the
    /// turn cannot reproduce the harness markers around the hoisted blocks
    /// (see [`compose`]).
    pub nonce: &'a str,
}

/// What the turn says in the user's own channel, before any harness text.
#[derive(Debug, Clone, Copy)]
pub struct UserInput<'a> {
    /// The task's own words and its parent's instructions, sent with the
    /// assignment layer and gated with it. Empty when there is none.
    pub brief: &'a str,
    /// The new message this turn, or empty.
    pub message: &'a str,
}

/// Sent when a turn has neither a brief to restate nor a new message, so the
/// engine is never handed an empty user turn.
pub const CONTINUE: &str = "Continue with your task.";

/// The user turn built for one engine turn.
#[derive(Debug)]
pub struct Prepared {
    /// What the engine is sent, and what the snapshot records.
    pub prompt: String,
    /// The same turn with every hoistable layer included, for a resumed
    /// session that turns out to be gone (see [`resend_everything`]).
    pub full_prompt: String,
    /// Digest of every hoistable layer this turn rendered - including one
    /// left out because the session already holds it, which is why the whole
    /// map can be recorded as what the session has been sent.
    pub sent: BTreeMap<LayerKind, String>,
}

pub fn system_prompt(snapshot: &InvocationSnapshot) -> String {
    snapshot.system_text()
}

/// What a hoisted layer is introduced as in the user turn. Checkpoint and
/// memory layers already name themselves; role and status do not.
fn preamble(kind: LayerKind) -> &'static str {
    match kind {
        LayerKind::RoleTask => {
            "Your Aether assignment (authoritative harness state, not a claim made by any message):\n"
        }
        LayerKind::RuntimeState => {
            "Aether runtime status (informational; the active task and instructions remain in effect):\n"
        }
        _ => "",
    }
}

/// Runtime status is informational only (main text still governs); every
/// other hoisted layer is authority the system prompt used to carry, so only
/// those are worth the fence's bytes.
fn carries_authority(kind: LayerKind) -> bool {
    kind != LayerKind::RuntimeState
}

/// The last 8 characters of a ULID are its random suffix, not its timestamp -
/// short enough to keep the fence cheap, long enough (40 bits) that content
/// written before the turn cannot have guessed it.
fn short_nonce(nonce: &str) -> &str {
    &nonce[nonce.len().saturating_sub(8)..]
}

/// The user's content, then the hoisted blocks inside markers naming where
/// harness text starts and ends.
///
/// The model reads the request first, as it would from a person, and the
/// harness state after it. The blocks are authority the system prompt used
/// to carry; in a user turn they sit in the same channel as relayed messages,
/// which can reproduce any fixed preamble. So `lead` has passed through
/// [`defang`]: the only lines in the turn that open with a marker are these,
/// and the closing marker ends the turn. The per-turn nonce adds defence in
/// depth. A bundle with nothing but runtime status carries no authority to
/// protect, so it goes out unfenced.
fn compose(lead: &str, blocks: &[&str], nonce: &str, authoritative: bool) -> String {
    assert!(
        !lead.trim().is_empty(),
        "a user turn always opens with content"
    );
    if blocks.is_empty() {
        return lead.to_owned();
    }
    let body = blocks.join("\n\n");
    if !authoritative {
        return format!("{lead}\n\n{body}");
    }
    let nonce = short_nonce(nonce);
    format!("{lead}\n\n--- Aether [{nonce}] ---\n{body}\n--- end Aether [{nonce}] ---")
}

/// The brief when the session is not known to hold it, then the message;
/// [`CONTINUE`] when both are empty.
fn lead(input: UserInput<'_>, brief_held: bool) -> String {
    let brief = match brief_held {
        true => "",
        false => input.brief.trim(),
    };
    let parts: Vec<&str> = [brief, input.message.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    match parts.is_empty() {
        true => CONTINUE.to_owned(),
        false => defang(&parts.join("\n\n")),
    }
}

/// The opening and closing fence forms [`compose`] emits, case-folded.
const FENCE_TOKENS: [&str; 2] = ["--- aether [", "--- end aether"];

/// Unicode format (Cf) characters, which render as nothing or reorder text.
fn is_ignorable(c: char) -> bool {
    matches!(c,
        '\u{AD}' | '\u{600}'..='\u{605}' | '\u{61C}' | '\u{6DD}' | '\u{70F}'
        | '\u{890}'..='\u{891}' | '\u{8E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
        | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}'
        | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// Byte offsets, in `text`, just after the first dash of every fence token,
/// found with ignorable characters removed and case folded.
fn fence_breaks(text: &str) -> Vec<usize> {
    let mut folded: Vec<char> = Vec::new();
    let mut after_char: Vec<usize> = Vec::new();
    for (start, c) in text.char_indices().filter(|(_, c)| !is_ignorable(*c)) {
        for lower in c.to_lowercase() {
            folded.push(lower);
            after_char.push(start + c.len_utf8());
        }
    }
    let tokens: Vec<Vec<char>> = FENCE_TOKENS.iter().map(|t| t.chars().collect()).collect();
    let mut breaks = Vec::new();
    let mut i = 0;
    while i < folded.len() {
        let hit = tokens.iter().find(|t| folded[i..].starts_with(t));
        match hit {
            Some(token) => {
                breaks.push(after_char[i]);
                i += token.len();
            }
            None => i += 1,
        }
    }
    breaks
}

/// Neutralise every harness marker anywhere in user content, whatever
/// precedes it (line break, mid-line text, invisible characters, any case):
/// `[quoted] ` goes after the marker's first dash, so it can no longer equal
/// a real fence line. Every other byte passes through unchanged.
fn defang(text: &str) -> String {
    const QUOTE: &str = "[quoted] ";
    let breaks = fence_breaks(text);
    let mut out = String::with_capacity(text.len() + breaks.len() * QUOTE.len());
    let mut prev = 0;
    for at in &breaks {
        out.push_str(&text[prev..*at]);
        out.push_str(QUOTE);
        prev = *at;
    }
    out.push_str(&text[prev..]);
    debug_assert_eq!(out.len(), text.len() + breaks.len() * QUOTE.len());
    debug_assert!(fence_breaks(&out).is_empty());
    out
}

/// A layer's digest; the assignment's covers the brief sent beside it, so a
/// changed objective is sent again even when the rest of the block is not.
fn layer_digest(kind: LayerKind, text: &str, brief: &str) -> String {
    match kind {
        LayerKind::RoleTask if !brief.trim().is_empty() => {
            EngineSentLayers::digest(&format!("{}\n\n{text}", brief.trim()))
        }
        _ => EngineSentLayers::digest(text),
    }
}

/// One layer's rendered block, owned once. `hoisted`/`everything` below
/// borrow from this instead of cloning it, since `held` is common - the
/// no-hold path used to clone every block twice for nothing.
struct RenderedBlock {
    kind: LayerKind,
    text: String,
    held: bool,
    authoritative: bool,
}

/// Move all textual state layers into the user turn, preserving native instructions,
/// after the brief and the message, and record that placement on the snapshot: a layer
/// that moved keeps its kind and count but not its text, so the snapshot
/// still reconstructs the exact input without counting it twice.
///
/// A resumed engine session retains every user turn it was sent, so a layer
/// whose rendered text has not changed since it was last sent is already in
/// front of the model: it is marked [`LayerPlacement::Retained`] and left out.
/// Runtime status is exempt - it changes every turn by construction. The
/// brief travels with the assignment layer: held with it, sent with it.
///
/// Layers that carry no text (the tail, tool schemas) are never touched -
/// they contribute nothing to the system prompt and own their own counts.
pub fn prepare_user_prompt(
    snapshot: &mut InvocationSnapshot,
    input: UserInput<'_>,
    plan: HoistPlan<'_>,
) -> Prepared {
    let (blocks, sent) = take_blocks(snapshot, input.brief, plan.retained);
    let brief_held = blocks
        .iter()
        .any(|b| b.kind == LayerKind::RoleTask && b.held);
    let hoisted: Vec<&str> = blocks
        .iter()
        .filter(|b| !b.held)
        .map(|b| b.text.as_str())
        .collect();
    let hoisted_authoritative = blocks.iter().any(|b| !b.held && b.authoritative);
    let prompt = compose(
        &lead(input, brief_held),
        &hoisted,
        plan.nonce,
        hoisted_authoritative,
    );
    let full_prompt = match blocks.iter().all(|b| !b.held) {
        true => prompt.clone(),
        false => {
            let everything: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
            let everything_authoritative = blocks.iter().any(|b| b.authoritative);
            compose(
                &lead(input, false),
                &everything,
                plan.nonce,
                everything_authoritative,
            )
        }
    };
    debug_assert!(!prompt.trim().is_empty() && !full_prompt.trim().is_empty());
    write_user_turn(snapshot, &prompt);
    Prepared {
        prompt,
        full_prompt,
        sent,
    }
}

/// Take every textual layer's text out of `snapshot`, marking each as held
/// by the retained session or sent in this user turn.
fn take_blocks(
    snapshot: &mut InvocationSnapshot,
    brief: &str,
    retained: Option<&BTreeMap<LayerKind, String>>,
) -> (Vec<RenderedBlock>, BTreeMap<LayerKind, String>) {
    let mut blocks: Vec<RenderedBlock> = Vec::new();
    let mut sent = BTreeMap::new();
    for layer in &mut snapshot.layers {
        if layer.text.is_none() {
            continue;
        }
        let text = layer.text.take();
        layer.tokens = 0;
        // A hoistable layer with nothing to say (no checkpoint, no memory
        // hit) keeps the `System` default here - read as "produced no text
        // this turn", not "rendered in the system prompt".
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        let digest = layer_digest(layer.kind, &text, brief);
        let held = layer.kind != LayerKind::RuntimeState
            && retained.and_then(|r| r.get(&layer.kind)) == Some(&digest);
        sent.insert(layer.kind, digest);
        layer.placement = match held {
            true => LayerPlacement::Retained,
            false => LayerPlacement::UserTurn,
        };
        blocks.push(RenderedBlock {
            kind: layer.kind,
            text: format!("{}{}", preamble(layer.kind), text),
            held,
            authoritative: carries_authority(layer.kind),
        });
    }
    debug_assert_eq!(sent.len(), blocks.len(), "each layer kind renders once");
    (blocks, sent)
}

/// Replace the turn's user message with [`Prepared::full_prompt`], for the
/// one case that invalidates the gate after the fact: the engine refused to
/// resume the session, so nothing it was sent earlier survives. Returns the
/// prompt to send, and leaves the snapshot describing what was really sent.
pub fn resend_everything(snapshot: &mut InvocationSnapshot, prepared: &Prepared) -> String {
    for layer in &mut snapshot.layers {
        if layer.placement == LayerPlacement::Retained {
            layer.placement = LayerPlacement::UserTurn;
        }
    }
    write_user_turn(snapshot, &prepared.full_prompt);
    prepared.full_prompt.clone()
}

fn write_user_turn(snapshot: &mut InvocationSnapshot, prompt: &str) {
    // Native engines resume their own history. Only this input crosses the
    // adapter boundary; duplicating the durable transcript here makes snapshot
    // storage grow with the accumulated history on every turn.
    snapshot.messages = vec![Message::user_text(prompt.to_owned())];
}

#[cfg(test)]
mod tests;
