//! Regex search across workspace files.

use std::borrow::Cow;
use std::path::Path;

use aether_core::tool::{ResourceKey, SideEffectClass, ToolDescriptor, ToolOutcome};
use async_trait::async_trait;
use globset::GlobBuilder;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::fs::{resolve_path, resource_paths};
use crate::output::{SEARCH_PREVIEW_BYTES, append_search_depth_notice};
use crate::tool::{Tool, ToolContext, ToolError, ToolExecution, parse_input};

const DEFAULT_MAX_RESULTS: usize = 100;
const LINE_PREVIEW_BYTES: usize = 1024;
const ELISION: &str = "[...]";
/// Files larger than this are skipped; they are rarely source and dominate time.
const MAX_FILE_BYTES: u64 = 4 << 20;

#[derive(Debug)]
pub struct GrepTool;

#[derive(Debug, Deserialize)]
struct Input {
    pattern: String,
    #[serde(default = "dot")]
    path: String,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    context: usize,
    #[serde(default)]
    max_results: Option<usize>,
}

fn dot() -> String {
    ".".into()
}

#[async_trait]
impl Tool for GrepTool {
    fn descriptor(&self) -> ToolDescriptor {
        super::descriptor(
            "grep",
            "Search regular file contents with a regular expression. Output is `path:line:col: text`, \
             with optional context lines. Long lines and large results are capped. \
             Honors .gitignore and skips binary files.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Rust-syntax regular expression."},
                    "path": {"type": "string", "default": ".", "description": "Regular file or directory to search."},
                    "glob": {"type": "string", "description": "Only search files matching this glob, e.g. `*.rs`."},
                    "ignore_case": {"type": "boolean", "default": false},
                    "context": {"type": "integer", "minimum": 0, "default": 0, "description": "Lines of context around each match."},
                    "max_results": {"type": "integer", "minimum": 1, "default": 100}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            SideEffectClass::ReadOnly,
            false,
        )
    }

    fn resources(&self, input: &Value, ctx: &ToolContext) -> Vec<ResourceKey> {
        resource_paths(ctx, input["path"].as_str().unwrap_or("."))
            .into_iter()
            .map(ResourceKey::dir)
            .collect()
    }

    async fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> Result<ToolExecution, ToolError> {
        let input: Input = parse_input(input)?;
        let root = resolve_path(ctx, &input.path)?;
        let kind = crate::fs::file_type(&root)?;
        if !matches!(
            kind,
            nix::sys::stat::SFlag::S_IFREG | nix::sys::stat::SFlag::S_IFDIR
        ) {
            return Err(ToolError::InvalidInput(format!(
                "{} is not a regular file or directory",
                input.path
            )));
        }
        let search = Search::from_input(&input)?;
        let cancel = cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let (preview, limit, depth_notice) =
            tokio::task::spawn_blocking(move || search.run(&root, &cancel))
                .await
                .map_err(|e| ToolError::Internal(e.to_string()))??;
        Ok(ToolExecution::Outcome(preview.outcome(
            &input.pattern,
            limit,
            depth_notice.as_deref(),
        )))
    }
}

struct Search {
    regex: regex::Regex,
    glob: Option<globset::GlobMatcher>,
    context: usize,
    max_results: usize,
}

impl Search {
    fn from_input(input: &Input) -> Result<Self, ToolError> {
        let pattern = &input.pattern;
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(input.ignore_case)
            .build()
            .map_err(|e| ToolError::InvalidInput(format!("bad regex `{pattern}`: {e}")))?;
        let glob = input
            .glob
            .as_ref()
            .map(|g| {
                GlobBuilder::new(g)
                    .literal_separator(false)
                    .build()
                    .map(|g| g.compile_matcher())
                    .map_err(|e| ToolError::InvalidInput(format!("bad glob `{g}`: {e}")))
            })
            .transpose()?;
        Ok(Self {
            regex,
            glob,
            context: input.context,
            max_results: input.max_results.unwrap_or(DEFAULT_MAX_RESULTS).max(1),
        })
    }

    fn run(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<(Preview, Option<Limit>, Option<String>), ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let mut preview = Preview::default();
        let mut walker = crate::walk::Walk::new(root, crate::walk::Options::default())?;
        let mut limit = None;
        while let Some(entry) = walker.next_entry(Some(cancel)) {
            let entry = entry?;
            if !entry.is_file() || entry.size().is_none_or(|size| size > MAX_FILE_BYTES) {
                continue;
            }
            let base = if entry.depth() == 0 {
                root.parent().unwrap_or(root)
            } else {
                root
            };
            let rel = entry.path().strip_prefix(base).unwrap_or(entry.path());
            if self
                .glob
                .as_ref()
                .is_some_and(|g| !g.is_match(rel) && !g.is_match(entry.file_name()))
            {
                continue;
            }
            let Ok(bytes) = entry.read() else {
                continue;
            };
            if super::looks_binary(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            limit = self.scan_lines(&mut preview, &rel.to_string_lossy(), text.lines(), cancel)?;
            if limit.is_some() {
                break;
            }
        }
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        assert!(preview.matches <= self.max_results);
        assert!(preview.text.len() <= SEARCH_PREVIEW_BYTES);
        Ok((preview, limit, walker.depth_limit_notice()))
    }

    fn scan_lines<'a>(
        &self,
        preview: &mut Preview,
        path: &str,
        lines: impl Iterator<Item = &'a str> + Clone,
        cancel: &CancellationToken,
    ) -> Result<Option<Limit>, ToolError> {
        let mut lines = lines.enumerate();
        // Keep a second cursor at the start of the preceding context window.
        let mut before = lines.clone();
        while let Some((i, line)) = lines.next() {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if let Some(found) = self.regex.find(line) {
                if preview.matches == self.max_results {
                    return Ok(Some(Limit::Matches));
                }
                let start = found.start();
                let col = line[..start].chars().count() + 1;
                let excerpt = line_preview(line, start);
                let row = format!("{path}:{}:{col}: {excerpt}", i + 1);
                let context = (self.context > 0).then(|| {
                    (
                        before.clone().take(i.min(self.context)),
                        lines.clone().take(self.context),
                    )
                });
                if !preview.push_match(&row, excerpt.len() != line.len(), path, context) {
                    return Ok(Some(Limit::Bytes));
                }
            }
            if self.context > 0 && i >= self.context {
                before.next();
            }
        }
        Ok(None)
    }
}

enum Limit {
    Matches,
    Bytes,
}

#[derive(Default)]
struct Preview {
    text: String,
    matches: usize,
    elided_lines: bool,
}

impl Preview {
    fn push_match<'a, I: Iterator<Item = (usize, &'a str)>>(
        &mut self,
        row: &str,
        elided: bool,
        path: &str,
        context: Option<(I, I)>,
    ) -> bool {
        let separator = if context.is_some() { 3 } else { 0 };
        if self.row_bytes(row) + separator > SEARCH_PREVIEW_BYTES - self.text.len() {
            return false;
        }
        self.elided_lines |= elided;
        let Some((before, after)) = context else {
            self.push_row(row);
            self.matches += 1;
            return true;
        };
        let before_fits = self.push_context(path, before, row.len() + 1 + separator);
        assert!(self.row_bytes(row) + separator <= SEARCH_PREVIEW_BYTES - self.text.len());
        self.push_row(row);
        self.matches += 1;
        let after_fits = before_fits && self.push_context(path, after, separator);
        self.push_row("--");
        assert!(self.text.len() <= SEARCH_PREVIEW_BYTES);
        before_fits && after_fits
    }

    fn push_context<'a>(
        &mut self,
        path: &str,
        lines: impl Iterator<Item = (usize, &'a str)>,
        reserve: usize,
    ) -> bool {
        for (i, line) in lines {
            let excerpt = line_preview(line, 0);
            let row = format!("{path}-{}- {excerpt}", i + 1);
            if self.row_bytes(&row) + reserve > SEARCH_PREVIEW_BYTES - self.text.len() {
                return false;
            }
            self.elided_lines |= excerpt.len() != line.len();
            self.push_row(&row);
        }
        true
    }

    fn row_bytes(&self, row: &str) -> usize {
        row.len() + usize::from(!self.text.is_empty())
    }

    fn push_row(&mut self, row: &str) {
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(row);
    }

    fn outcome(mut self, pattern: &str, limit: Option<Limit>, depth: Option<&str>) -> ToolOutcome {
        let capped = limit.is_some() || self.elided_lines;
        match limit {
            Some(Limit::Matches) => self.text.push_str(&format!(
                "\n[stopped after {} matches; narrow the pattern or path]",
                self.matches
            )),
            Some(Limit::Bytes) => {
                if !self.text.is_empty() {
                    self.text.push('\n');
                }
                self.text
                    .push_str("[search output capped; matches or context omitted]");
            }
            None if self.text.is_empty() => self.text = format!("No matches for `{pattern}`"),
            None => {}
        }
        if self.elided_lines {
            self.text
                .push_str("\n[long lines capped; [...] marks elision]");
        }
        if let Some(notice) = depth {
            append_search_depth_notice(&mut self.text, notice);
        }
        ToolOutcome {
            content: self.text,
            structured: Some(json!({ "matches": self.matches, "capped": capped })),
            truncated: capped || depth.is_some(),
            side_effect_occurred: Some(false),
            ..Default::default()
        }
    }
}

fn line_preview(line: &str, focus: usize) -> Cow<'_, str> {
    assert!(line.is_char_boundary(focus));
    if line.len() <= LINE_PREVIEW_BYTES {
        return Cow::Borrowed(line);
    }
    let mut start = focus.saturating_sub(LINE_PREVIEW_BYTES / 2);
    while !line.is_char_boundary(start) {
        start -= 1;
    }
    let head = if start == 0 { "" } else { ELISION };
    let mut end = (start + LINE_PREVIEW_BYTES - head.len()).min(line.len());
    if end < line.len() {
        end -= ELISION.len();
        while !line.is_char_boundary(end) {
            end -= 1;
        }
    }
    assert!(start <= focus && focus <= end && end - start < line.len());
    let tail = if end == line.len() { "" } else { ELISION };
    Cow::Owned(format!("{head}{}{tail}", &line[start..end]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ctx_in;

    async fn grep(ctx: &ToolContext, input: Value) -> Result<ToolOutcome, ToolError> {
        match GrepTool
            .execute(input, ctx, CancellationToken::new())
            .await?
        {
            ToolExecution::Outcome(o) => Ok(o),
            ToolExecution::Action(_) => Err(ToolError::Internal("unexpected".into())),
        }
    }

    #[tokio::test]
    async fn bounds_preview_bytes_and_preserves_small_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let ctx = ctx_in(dir.path());
        for (label, fixture) in [
            ("small", "head\nneedle\ntail\n".to_owned()),
            ("giant", format!("needle{}\n", "a".repeat(1 << 20))),
            ("many", "needle\n".repeat(10_000)),
        ] {
            std::fs::write(&path, fixture).unwrap();
            let out = grep(
                &ctx,
                json!({
                    "pattern": "needle", "max_results": 20_000, "context": 1
                }),
            )
            .await
            .unwrap();
            let stats = out.structured.unwrap();
            println!(
                "{label}: {} bytes, {stats}, truncated={}",
                out.content.len(),
                out.truncated
            );
            match label {
                "small" => {
                    assert_eq!(out.content, "f-1- head\nf:2:1: needle\nf-3- tail\n--");
                    assert_eq!(stats, json!({"matches": 1, "capped": false}));
                    assert!(!out.truncated);
                }
                "giant" => {
                    assert!(out.content.starts_with("f:1:1: needle"));
                    assert!(out.content.contains("[...]\n--"));
                    assert!(out.content.len() <= LINE_PREVIEW_BYTES + 100);
                    assert_eq!(stats, json!({"matches": 1, "capped": true}));
                    assert!(out.truncated);
                }
                _ => {
                    let shown = out
                        .content
                        .lines()
                        .filter(|row| row.starts_with("f:"))
                        .count();
                    assert!(shown > 100 && shown < 10_000);
                    assert_eq!(stats, json!({"matches": shown, "capped": true}));
                    assert!(out.truncated && out.content.contains("[search output capped"));
                    assert!(out.content.len() <= SEARCH_PREVIEW_BYTES + 100);
                }
            }
        }
    }

    #[tokio::test]
    async fn long_unicode_lines_keep_match_locations_and_whole_characters() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = "é".repeat(LINE_PREVIEW_BYTES);
        let text = format!("x{prefix}\n{prefix}needle{prefix}\n");
        std::fs::write(dir.path().join("unicode"), text).unwrap();
        let out = grep(&ctx_in(dir.path()), json!({"pattern": "x|needle"}))
            .await
            .unwrap();
        let mut rows = out.content.lines();
        let first = rows.next().unwrap();
        assert_eq!(first, format!("unicode:1:1: x{}[...]", "é".repeat(509)));
        let second = rows.next().unwrap();
        assert!(second.starts_with("unicode:2:1025: [...]"));
        assert!(second.contains("needle"));
        assert!(second.ends_with("[...]"));
        assert_eq!(
            out.structured.unwrap(),
            json!({"matches": 2, "capped": true})
        );
    }

    #[tokio::test]
    async fn huge_context_leaves_room_for_the_match() {
        let dir = tempfile::tempdir().unwrap();
        let context = format!("{}\n", "a".repeat(1000)).repeat(100);
        std::fs::write(dir.path().join("f"), format!("{context}needle\n{context}")).unwrap();
        let out = grep(
            &ctx_in(dir.path()),
            json!({"pattern": "needle", "context": 1_000_000}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("\nf:101:1: needle\n"));
        assert!(
            out.content
                .ends_with("[search output capped; matches or context omitted]")
        );
        assert_eq!(
            out.structured.unwrap(),
            json!({"matches": 1, "capped": true})
        );
        assert!(out.content.len() <= SEARCH_PREVIEW_BYTES + 100);
    }

    #[test]
    fn cancels_between_lines_of_a_file() {
        let cancel = CancellationToken::new();
        let search =
            Search::from_input(&parse_input(json!({"pattern": "needle"})).unwrap()).unwrap();
        let lines = ["needle", "cancel", "needle"].into_iter().inspect(|line| {
            if *line == "cancel" {
                cancel.cancel();
            }
        });
        let mut preview = Preview::default();
        let result = search.scan_lines(&mut preview, "f", lines, &cancel);
        assert!(matches!(result, Err(ToolError::Cancelled)));
        assert_eq!(preview.text, "f:1:1: needle");
    }

    #[test]
    fn rejects_a_root_symlink_swapped_after_scope_resolution() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("root")).unwrap();
        std::fs::write(outside.path().join("outside-secret"), "secret").unwrap();
        let root = resolve_path(&ctx_in(workspace.path()), "root").unwrap();
        std::fs::rename(&root, workspace.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root).unwrap();
        let result = Search {
            regex: RegexBuilder::new("secret").build().unwrap(),
            glob: None,
            context: 0,
            max_results: 100,
        }
        .run(&root, &CancellationToken::new())
        .map(|(preview, _, _)| preview.text);
        assert!(result.is_err(), "swapped root must fail: {result:?}");
    }

    #[tokio::test]
    async fn finds_matches_with_context_and_glob() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "one\nfn target() {}\nthree\n").unwrap();
        std::fs::write(dir.path().join("notes.md"), "Target here\n").unwrap();
        std::fs::write(dir.path().join("bin"), [0u8, 116, 97, 114, 103, 101, 116]).unwrap();
        let ctx = ctx_in(dir.path());
        let out = grep(&ctx, json!({"pattern": "target", "context": 1}))
            .await
            .unwrap();
        assert!(out.content.contains("src/a.rs:2:4: fn target() {}"));
        assert!(out.content.contains("src/a.rs-1- one"));
        assert!(out.content.contains("src/a.rs-3- three"));
        assert!(
            !out.content.contains("notes.md"),
            "case sensitive by default"
        );
        let out = grep(
            &ctx,
            json!({"pattern": "target", "ignore_case": true, "glob": "*.md"}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("notes.md:1:1: Target here"));
        assert!(!out.content.contains("a.rs"));
        assert_eq!(out.structured.unwrap()["matches"], 1);
    }

    #[tokio::test]
    async fn caps_results_and_rejects_bad_regex() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), "x\nx\nx\n").unwrap();
        let ctx = ctx_in(dir.path());
        let out = grep(&ctx, json!({"pattern": "x", "max_results": 2}))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.content.contains("[stopped after 2 matches"));
        let exact = grep(&ctx, json!({"pattern": "x", "max_results": 3}))
            .await
            .unwrap();
        assert_eq!(exact.content, "f:1:1: x\nf:2:1: x\nf:3:1: x");
        assert_eq!(
            exact.structured.unwrap(),
            json!({"matches": 3, "capped": false})
        );
        assert!(!exact.truncated);
        assert!(matches!(
            grep(&ctx, json!({"pattern": "("})).await,
            Err(ToolError::InvalidInput(_))
        ));
        let out = grep(&ctx, json!({"pattern": "nomatch"})).await.unwrap();
        assert!(out.content.starts_with("No matches"));
    }
}
