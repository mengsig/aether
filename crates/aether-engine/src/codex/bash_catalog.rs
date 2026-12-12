//! Codex model metadata can turn on code mode and native tools independently of flags.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use crate::{EngineError, EngineTurn};

pub(crate) async fn prepare(
    program: &str,
    turn: &EngineTurn,
    cancel: &CancellationToken,
) -> Result<NamedTempFile, EngineError> {
    crate::ensure_workspace(&turn.cwd)?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(["debug", "models", "--bundled"])
        .current_dir(&turn.cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    crate::strip_hidden(&mut command, &turn.hidden_env);
    let exit = tokio::select! {
        _ = cancel.cancelled() => return Err(EngineError::Exited("Codex catalog probe cancelled".into())),
        result = tokio::time::timeout(Duration::from_secs(10), command.output()) => result,
    };
    let output = exit
        .map_err(|_| EngineError::Unsupported("Codex bundled model catalog timed out".into()))?
        .map_err(|error| crate::spawn_error(program, &turn.cwd, error))?;
    if !output.status.success() {
        return Err(EngineError::Unsupported(format!(
            "bash_only needs Codex debug models --bundled (exited {})",
            output.status
        )));
    }
    let catalog = shell_catalog(&output.stdout, turn.model.as_deref())?;
    let file = match &turn.temp_dir {
        Some(dir) => NamedTempFile::new_in(dir),
        None => NamedTempFile::new(),
    }
    .map_err(|source| EngineError::Spawn {
        program: program.into(),
        source,
    })?;
    debug_assert!(file.path().is_absolute());
    serde_json::to_writer(file.as_file(), &catalog).map_err(|error| {
        EngineError::Unsupported(format!("could not write Codex shell catalog: {error}"))
    })?;
    Ok(file)
}

pub(crate) fn config_arg(catalog: &NamedTempFile) -> String {
    format!(
        "model_catalog_json={}",
        json!(catalog.path().to_string_lossy())
    )
}

fn shell_catalog(bytes: &[u8], model: Option<&str>) -> Result<Value, EngineError> {
    let invalid =
        || EngineError::Unsupported("Codex returned an invalid bundled model catalog".into());
    let mut catalog: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .filter(|models| !models.is_empty())
        .ok_or_else(invalid)?;
    let mut known = model.is_none_or(|id| id == "default");
    for info in models {
        let info = info.as_object_mut().ok_or_else(invalid)?;
        let slug = info
            .get("slug")
            .and_then(Value::as_str)
            .filter(|slug| !slug.is_empty())
            .ok_or_else(invalid)?;
        known |= model == Some(slug);
        info.insert("tool_mode".into(), json!("direct"));
        info.insert("apply_patch_tool_type".into(), Value::Null);
        info.insert("experimental_supported_tools".into(), json!([]));
        info.insert("supports_search_tool".into(), json!(false));
    }
    if !known {
        return Err(EngineError::Unsupported(
            "bash_only requires a model from this Codex CLI's bundled catalog".into(),
        ));
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_catalog_keeps_model_settings_and_removes_indirect_tools() {
        let catalog = br#"{"models":[{"slug":"gpt-6-astra","shell_type":"unified_exec","tool_mode":"code_mode_only","base_instructions":"baseline","apply_patch_tool_type":"freeform","experimental_supported_tools":["clock"],"supports_search_tool":true}]}"#;
        let shell = shell_catalog(catalog, Some("gpt-6-astra")).unwrap();
        let model = &shell["models"][0];
        assert_eq!(model["slug"], "gpt-6-astra");
        assert_eq!(model["shell_type"], "unified_exec");
        assert_eq!(model["base_instructions"], "baseline");
        assert_eq!(model["tool_mode"], "direct");
        assert!(model["apply_patch_tool_type"].is_null());
        assert_eq!(model["experimental_supported_tools"], json!([]));
        assert_eq!(model["supports_search_tool"], false);
        assert!(shell_catalog(catalog, Some("missing-model")).is_err());
        assert!(shell_catalog(br#"{"models": [true]}"#, None).is_err());
    }
}
