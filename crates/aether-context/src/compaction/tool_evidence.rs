//! Extract bounded tool evidence from the folded transcript and its receipts.

use std::collections::{HashMap, VecDeque};

use aether_core::checkpoint::{ToolEvidence, ToolEvidenceRecord};
use aether_core::event::EventKind;
use aether_core::id::{AgentId, ArtifactId, InvocationId};
use aether_core::model::{ContentBlock, ToolResultBlock};
use aether_core::redact::Redactor;
use aether_core::tool::ToolOutcome;
use aether_store::{Store, ToolEventScope, TranscriptEntry};

use super::{CompactionError, CompactionInputs};

const EVIDENCE_BYTES: usize = 16 * 1024;
const MAX_RECORDS: usize = 48;
const ARGUMENT_BYTES: usize = 256;
const LINE_BYTES: usize = 256;

struct Call<'a> {
    id: &'a str,
    name: &'a str,
    input: &'a serde_json::Value,
    invocation: Option<InvocationId>,
}

struct FoldedResult<'a> {
    seq: u64,
    block_index: usize,
    call: Option<Call<'a>>,
    content: &'a [ToolResultBlock],
    is_error: bool,
}

struct Receipt {
    seq: u64,
    exit_code: Option<i32>,
    artifact: Option<ArtifactId>,
    output_log: Option<String>,
}

pub(super) fn collect(
    inputs: &CompactionInputs<'_>,
    store: Option<&dyn Store>,
    redactor: &Redactor,
) -> Result<ToolEvidence, CompactionError> {
    let (folded, count) = folded_results(inputs.entries);
    let previous = inputs.previous.map(|c| &c.tool_evidence);
    let previous_records = previous.map_or(&[][..], |e| e.results.as_slice());
    let mut evidence = ToolEvidence {
        omitted_results: count
            .saturating_add(previous.map_or(0, |e| e.omitted_results))
            .saturating_add(previous_records.len()),
        results: Vec::new(),
    };
    let envelope_bytes = serde_json::to_vec(&evidence)?.len();
    debug_assert!(envelope_bytes < EVIDENCE_BYTES);
    let mut remaining = EVIDENCE_BYTES - envelope_bytes;
    let mut receipts = HashMap::new();
    for is_error in [true, false] {
        for result in folded[usize::from(is_error)].iter().rev() {
            if evidence.results.len() == MAX_RECORDS {
                break;
            }
            let receipt = find_receipt(store, inputs.agent.id, result, &mut receipts)?;
            keep_record(
                &mut evidence,
                result.record(receipt, redactor),
                &mut remaining,
            )?;
        }
        for record in previous_records
            .iter()
            .rev()
            .filter(|r| r.is_error == is_error)
        {
            if evidence.results.len() == MAX_RECORDS {
                break;
            }
            keep_record(&mut evidence, record.clone(), &mut remaining)?;
        }
    }
    evidence
        .results
        .sort_by_key(|r| (r.result_seq, r.block_index));
    debug_assert!(evidence.results.len() <= MAX_RECORDS);
    debug_assert!(serde_json::to_vec(&evidence)?.len() <= EVIDENCE_BYTES);
    Ok(evidence)
}

fn keep_record(
    evidence: &mut ToolEvidence,
    record: ToolEvidenceRecord,
    remaining: &mut usize,
) -> Result<(), serde_json::Error> {
    // Count a comma per record and reserve the largest possible omission count.
    let bytes = serde_json::to_vec(&record)?.len() + 1;
    if let Some(rest) = remaining.checked_sub(bytes) {
        debug_assert!(evidence.results.len() < MAX_RECORDS);
        debug_assert!(evidence.omitted_results > 0);
        *remaining = rest;
        evidence.omitted_results -= 1;
        evidence.results.push(record);
    }
    Ok(())
}

fn folded_results(entries: &[TranscriptEntry]) -> ([VecDeque<FoldedResult<'_>>; 2], usize) {
    let mut calls = HashMap::new();
    let mut candidates = [VecDeque::new(), VecDeque::new()];
    let mut count = 0;
    for entry in entries {
        for (block_index, block) in entry.message.content.iter().enumerate() {
            match block {
                ContentBlock::ToolUse { id, name, input } => {
                    calls.insert(
                        id.as_str(),
                        Call {
                            id,
                            name,
                            input,
                            invocation: entry.invocation,
                        },
                    );
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let bucket = &mut candidates[usize::from(*is_error)];
                    if bucket.len() == MAX_RECORDS {
                        bucket.pop_front();
                    }
                    bucket.push_back(FoldedResult {
                        seq: entry.seq,
                        block_index,
                        call: calls.remove(tool_use_id.as_str()),
                        content,
                        is_error: *is_error,
                    });
                    count += 1;
                    debug_assert!(bucket.len() <= MAX_RECORDS);
                }
                _ => {}
            }
        }
    }
    debug_assert!(candidates.iter().map(VecDeque::len).sum::<usize>() <= count);
    (candidates, count)
}

fn find_receipt<'a>(
    store: Option<&dyn Store>,
    agent: AgentId,
    result: &FoldedResult<'_>,
    cache: &'a mut HashMap<InvocationId, HashMap<String, Receipt>>,
) -> aether_store::Result<Option<&'a Receipt>> {
    let (Some(store), Some(call)) = (store, result.call.as_ref()) else {
        return Ok(None);
    };
    let Some(invocation) = call.invocation else {
        return Ok(None);
    };
    let receipts = match cache.entry(invocation) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(receipts_for_invocation(store, agent, invocation)?)
        }
    };
    Ok(receipts
        .get(call.id)
        .filter(|receipt| receipt.seq < result.seq))
}

fn receipts_for_invocation(
    store: &dyn Store,
    agent: AgentId,
    invocation: InvocationId,
) -> aether_store::Result<HashMap<String, Receipt>> {
    let events = store.tool_events(agent, ToolEventScope::Invocation(invocation))?;
    let mut requests = Vec::new();
    let mut settled = HashMap::new();
    for event in events {
        debug_assert_eq!(event.agent_id, Some(agent));
        match event.kind {
            EventKind::ToolRequested { call, .. } => {
                debug_assert_eq!(call.invocation_id, Some(invocation));
                requests.push(call);
            }
            EventKind::ToolSucceeded { call, outcome } => {
                settled.entry(call).or_insert(Some((event.seq, outcome)));
            }
            EventKind::ToolFailed { call, .. }
            | EventKind::ToolDenied { call, .. }
            | EventKind::ToolCancelled { call } => {
                settled.entry(call).or_insert(None);
            }
            _ => {}
        }
    }
    Ok(requests
        .into_iter()
        .filter_map(|call| {
            let (seq, outcome) = settled.remove(&call.id).flatten()?;
            let receipt = Receipt::from_outcome(seq, &call.name, &outcome);
            Some((call.provider_call_id, receipt))
        })
        .collect())
}

impl Receipt {
    fn from_outcome(seq: u64, tool: &str, outcome: &ToolOutcome) -> Self {
        let fields = outcome
            .structured
            .as_ref()
            .filter(|_| matches!(tool, "bash" | "shell_output" | "shell_stop"));
        Self {
            seq,
            exit_code: fields
                .and_then(|fields| fields.get("exit_code"))
                .and_then(serde_json::Value::as_i64)
                .and_then(|n| i32::try_from(n).ok()),
            artifact: outcome.artifacts.first().copied(),
            output_log: fields
                .and_then(|fields| fields.get("output_path"))
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
        }
    }
}

impl FoldedResult<'_> {
    fn record(&self, receipt: Option<&Receipt>, redactor: &Redactor) -> ToolEvidenceRecord {
        let tool = self
            .call
            .as_ref()
            .map(|c| redactor.redact(c.name))
            .map(|name| name.into_owned());
        let arguments_preview = self.call.as_ref().map(|call| {
            prefix(&redactor.redact(&call.input.to_string()), ARGUMENT_BYTES).to_owned()
        });
        let output_log = receipt
            .and_then(|r| r.output_log.as_deref())
            .filter(|path| matches!(redactor.redact(path), std::borrow::Cow::Borrowed(_)))
            .map(str::to_owned);
        ToolEvidenceRecord {
            result_seq: self.seq,
            block_index: self.block_index,
            tool,
            arguments_preview,
            is_error: self.is_error,
            exit_code: receipt.and_then(|r| r.exit_code),
            key_lines: select_lines(self.content, receipt, redactor),
            artifact: receipt.and_then(|r| r.artifact),
            output_log,
        }
    }
}

fn select_lines(
    content: &[ToolResultBlock],
    receipt: Option<&Receipt>,
    redactor: &Redactor,
) -> Vec<String> {
    let mut excerpts: [Vec<Excerpt>; 4] = Default::default();
    let mut footers = FooterLines::default();
    for (block, content) in content.iter().enumerate() {
        let ToolResultBlock::Text { text } = content else {
            continue;
        };
        let text = redactor.redact(text);
        for (index, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if footers.capture((block, index), line) {
                continue;
            }
            footers = FooterLines::default();
            let kind = line_kind(trimmed);
            let (bucket, limit) = match kind {
                LineKind::Diagnostic => (&mut excerpts[0], 4),
                LineKind::SourceLocation => (&mut excerpts[1], 2),
                LineKind::OtherPath => (&mut excerpts[2], 2),
                LineKind::Preview => (&mut excerpts[3], 2),
            };
            add_excerpt(
                bucket,
                limit,
                kind == LineKind::Preview,
                (block, index),
                line,
            );
        }
    }
    let [diagnostics, locations, paths, preview] = excerpts;
    debug_assert!(diagnostics.len() <= 4);
    debug_assert!(locations.len() <= 2);
    let mut lines = if diagnostics.is_empty() {
        preview
    } else {
        diagnostics
    };
    lines.extend(locations.into_iter().chain(paths).take(2));
    lines.extend(footers.unrecorded(receipt));
    lines.sort_unstable_by_key(|(index, _)| *index);
    lines.into_iter().map(|(_, line)| line).collect()
}

type Excerpt = ((usize, usize), String);

#[derive(Default)]
struct FooterLines {
    exit: Option<Excerpt>,
    log: Option<Excerpt>,
    artifact: Option<Excerpt>,
}

impl FooterLines {
    fn capture(&mut self, position: (usize, usize), line: &str) -> bool {
        let trimmed = line.trim();
        let slot = if is_exit_line(trimmed) {
            &mut self.exit
        } else if trimmed.starts_with("[output log: ") && trimmed.ends_with(']') {
            &mut self.log
        } else if trimmed.starts_with("[full output stored as artifact ") && trimmed.ends_with(']')
        {
            &mut self.artifact
        } else {
            return false;
        };
        *slot = Some((position, prefix(trimmed, LINE_BYTES).to_owned()));
        true
    }

    fn unrecorded(self, receipt: Option<&Receipt>) -> impl Iterator<Item = Excerpt> {
        [
            self.exit
                .filter(|_| receipt.is_none_or(|r| r.exit_code.is_none())),
            self.log
                .filter(|_| receipt.is_none_or(|r| r.output_log.is_none())),
            self.artifact
                .filter(|_| receipt.is_none_or(|r| r.artifact.is_none())),
        ]
        .into_iter()
        .flatten()
    }
}

fn add_excerpt(
    excerpts: &mut Vec<Excerpt>,
    limit: usize,
    keep_last: bool,
    position: (usize, usize),
    line: &str,
) {
    debug_assert!(excerpts.len() <= limit);
    let excerpt = prefix(line, LINE_BYTES);
    if excerpts.iter().any(|(_, saved)| saved == excerpt) {
        return;
    }
    if excerpts.len() == limit && keep_last {
        excerpts.pop();
    }
    if excerpts.len() < limit {
        debug_assert!(excerpts.last().is_none_or(|(last, _)| *last < position));
        excerpts.push((position, excerpt.to_owned()));
    }
}

#[derive(PartialEq, Eq)]
enum LineKind {
    Diagnostic,
    SourceLocation,
    OtherPath,
    Preview,
}

fn line_kind(line: &str) -> LineKind {
    let lower = line.to_ascii_lowercase();
    if ["error", "failed", "panic", "traceback", "assertion"]
        .into_iter()
        .any(|word| lower.contains(word))
        || lower.starts_with("fail ")
        || lower.starts_with("--- fail:")
        || lower.starts_with("fail:")
        || (lower.starts_with("---- ") && lower.ends_with(" stdout ----"))
    {
        return LineKind::Diagnostic;
    }
    if line.starts_with("--> ")
        || line.starts_with("File \"")
        || line.split_once(':').is_some_and(|(path, rest)| {
            path.contains(['.', '/']) && rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        })
    {
        return LineKind::SourceLocation;
    }
    if line.contains('/') {
        return LineKind::OtherPath;
    }
    LineKind::Preview
}

fn is_exit_line(line: &str) -> bool {
    line == "[terminated by signal]"
        || line
            .strip_prefix("[exit code: ")
            .or_else(|| line.strip_prefix("[exit code "))
            .and_then(|value| value.strip_suffix(']'))
            .is_some_and(|value| value == "?" || value.parse::<i64>().is_ok())
}

fn prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
