//! Find files by glob pattern, newest first.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::Path;
use std::time::SystemTime;

use aether_core::tool::{ResourceKey, SideEffectClass, ToolDescriptor, ToolOutcome};
use async_trait::async_trait;
use globset::GlobBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::fs::{resolve_path, resource_paths};
use crate::output::{SEARCH_PREVIEW_BYTES, append_search_depth_notice};
use crate::tool::{Tool, ToolContext, ToolError, ToolExecution, parse_input};

const DEFAULT_MAX_RESULTS: usize = 200;

#[derive(Debug)]
pub struct GlobTool;

#[derive(Debug, Deserialize)]
struct Input {
    pattern: String,
    #[serde(default = "dot")]
    path: String,
    #[serde(default)]
    max_results: Option<usize>,
}

fn dot() -> String {
    ".".into()
}

#[async_trait]
impl Tool for GlobTool {
    fn descriptor(&self) -> ToolDescriptor {
        super::descriptor(
            "glob",
            "Find files matching a glob pattern such as `**/*.rs` or `src/**/test_*.py`, \
             relative to a directory. Results are sorted by modification time, newest first, \
             and honor .gitignore. Large results are capped.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern, matched against paths relative to `path`."},
                    "path": {"type": "string", "default": ".", "description": "Directory to search."},
                    "max_results": {"type": "integer", "minimum": 1, "default": 200}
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
        let Input {
            pattern,
            path,
            max_results,
        } = parse_input(input)?;
        let root = resolve_path(ctx, &path)?;
        if !crate::fs::file_type(&root).is_ok_and(|kind| kind == nix::sys::stat::SFlag::S_IFDIR) {
            return Err(ToolError::InvalidInput(format!(
                "{path} is not a directory"
            )));
        }
        let matcher = GlobBuilder::new(&pattern)
            .literal_separator(false)
            .build()
            .map_err(|e| ToolError::InvalidInput(format!("bad glob `{pattern}`: {e}")))?
            .compile_matcher();
        let max_results = max_results.unwrap_or(DEFAULT_MAX_RESULTS).max(1);
        let cancel = cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let (files, total, depth_notice) =
            tokio::task::spawn_blocking(move || search(&root, &matcher, max_results, &cancel))
                .await
                .map_err(|e| ToolError::Internal(e.to_string()))??;
        let mut content = if total == 0 {
            format!("No files match `{pattern}`")
        } else {
            files.join("\n")
        };
        if total > files.len() {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&format!("[showing {} of {total} matches]", files.len()));
        }
        if let Some(notice) = &depth_notice {
            append_search_depth_notice(&mut content, notice);
        }
        Ok(ToolExecution::Outcome(ToolOutcome {
            content,
            structured: Some(json!({ "matches": total })),
            truncated: total > files.len() || depth_notice.is_some(),
            side_effect_occurred: Some(false),
            ..Default::default()
        }))
    }
}

fn search(
    root: &Path,
    matcher: &globset::GlobMatcher,
    max_results: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<String>, usize, Option<String>), ToolError> {
    let mut hits = Hits::default();
    let mut total = 0;
    let mut walker = crate::walk::Walk::with_cancel(
        root,
        crate::walk::Options::default(),
        Some(cancel.clone()),
    )?;
    for entry in walker.by_ref() {
        let entry = entry?;
        if !entry.is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        if !matcher.is_match(rel) {
            continue;
        }
        total += 1;
        let mtime = entry.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        hits.push((Reverse(mtime), rel.display().to_string()), max_results);
    }
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let files: Vec<_> = hits
        .kept
        .into_sorted_vec()
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    assert!(files.len() <= total);
    assert!(files.len() <= max_results);
    Ok((files, total, walker.depth_limit_notice()))
}

type Hit = (Reverse<SystemTime>, String);

#[derive(Default)]
struct Hits {
    kept: BinaryHeap<Hit>,
    bytes: usize,
    first_omitted: Option<Hit>,
}

impl Hits {
    fn push(&mut self, hit: Hit, max_results: usize) {
        // A worse hit cannot fit the sorted prefix once a better hit has been omitted.
        if self
            .first_omitted
            .as_ref()
            .is_some_and(|cutoff| &hit >= cutoff)
        {
            return;
        }
        self.bytes += hit.1.len() + 1;
        self.kept.push(hit);
        while self.bytes > SEARCH_PREVIEW_BYTES + 1 || self.kept.len() > max_results {
            let Some(omitted) = self.kept.pop() else {
                unreachable!("an empty heap cannot exceed the preview budget");
            };
            assert!(self.bytes > omitted.1.len());
            self.bytes -= omitted.1.len() + 1;
            self.first_omitted = Some(omitted);
        }
        assert_eq!(self.bytes == 0, self.kept.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ctx_in;

    #[test]
    fn rejects_a_root_symlink_swapped_after_scope_resolution() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("root")).unwrap();
        std::fs::write(outside.path().join("outside-secret"), "secret").unwrap();
        let root = resolve_path(&ctx_in(workspace.path()), "root").unwrap();
        std::fs::rename(&root, workspace.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root).unwrap();
        let result = search(
            &root,
            &GlobBuilder::new("**").build().unwrap().compile_matcher(),
            100,
            &CancellationToken::new(),
        )
        .map(|(entries, _, _)| entries.join("\n"));
        assert!(result.is_err(), "swapped root must fail: {result:?}");
    }

    #[tokio::test]
    async fn matches_and_sorts_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/sub")).unwrap();
        std::fs::write(dir.path().join("src/old.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/sub/new.rs"), "").unwrap();
        std::fs::write(dir.path().join("README.md"), "").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::open(dir.path().join("src/old.rs"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let ctx = ctx_in(dir.path());
        let r = GlobTool
            .execute(
                json!({"pattern": "**/*.rs"}),
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let ToolExecution::Outcome(o) = r else {
            panic!()
        };
        assert_eq!(o.content, "src/sub/new.rs\nsrc/old.rs");
        let r = GlobTool
            .execute(
                json!({"pattern": "*.rs", "path": "src", "max_results": 1}),
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let ToolExecution::Outcome(o) = r else {
            panic!()
        };
        assert_eq!(o.content, "sub/new.rs\n[showing 1 of 2 matches]");
        assert_eq!(o.structured.unwrap(), json!({"matches": 2}));
    }

    #[tokio::test]
    async fn keeps_the_sorted_prefix_when_paths_exceed_the_preview_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in (0..200).rev() {
            let path = format!("{i:03}-{}", "a".repeat(220));
            std::fs::File::create(dir.path().join(&path))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            paths.push(path);
        }
        paths.reverse();
        let shown = (SEARCH_PREVIEW_BYTES + 1) / (paths[0].len() + 1);
        let ToolExecution::Outcome(out) = GlobTool
            .execute(
                json!({"pattern": "*", "max_results": 20_000}),
                &ctx_in(dir.path()),
                CancellationToken::new(),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            out.content,
            format!(
                "{}\n[showing {shown} of 200 matches]",
                paths[..shown].join("\n")
            )
        );
        assert!(out.truncated);
        assert_eq!(out.structured.unwrap(), json!({"matches": 200}));
    }

    #[test]
    fn never_fills_slack_with_a_path_ranked_after_an_omission() {
        let time = Reverse(SystemTime::UNIX_EPOCH);
        let best = (time, "a".repeat(SEARCH_PREVIEW_BYTES - 20));
        let evicted = (time, "b".repeat(30));
        let short = (time, "c".to_owned());
        let mut hits = Hits::default();
        hits.push(evicted.clone(), 10);
        hits.push(best.clone(), 10);
        assert_eq!(hits.first_omitted, Some(evicted));
        assert!(hits.bytes + short.1.len() <= SEARCH_PREVIEW_BYTES);
        hits.push(short, 10);
        assert_eq!(hits.kept.into_sorted_vec(), vec![best]);
    }

    #[tokio::test]
    async fn cancelled_glob_returns_a_cancellation_error() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = GlobTool
            .execute(json!({"pattern": "*"}), &ctx_in(dir.path()), cancel)
            .await;
        assert!(matches!(result, Err(ToolError::Cancelled)));
    }

    #[tokio::test]
    async fn bad_pattern_and_no_match() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path());
        assert!(matches!(
            GlobTool
                .execute(
                    json!({"pattern": "[invalid"}),
                    &ctx,
                    CancellationToken::new()
                )
                .await,
            Err(ToolError::InvalidInput(_))
        ));
        let r = GlobTool
            .execute(json!({"pattern": "*.zig"}), &ctx, CancellationToken::new())
            .await
            .unwrap();
        let ToolExecution::Outcome(o) = r else {
            panic!()
        };
        assert!(o.content.starts_with("No files match"));
    }
}
