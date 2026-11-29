use std::{collections::HashMap, process::Command, sync::Arc};

use aether_runtime::{Runtime, RuntimeConfig, RuntimeError};
use aether_tools::ToolRegistry;

#[test]
fn unknown_parity_ablation_is_a_startup_error() {
    if std::env::var_os("AETHER_PARITY_STARTUP_TEST").is_some() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(aether_store::SqliteStore::open_in_memory().unwrap());
        let models = Arc::new(aether_model::Models::load(Some(config_dir.path().into())).unwrap());
        let result = runtime.block_on(Runtime::start_with_engines(
            RuntimeConfig::default(),
            store,
            models,
            Arc::new(ToolRegistry::with_builtins()),
            None,
            HashMap::new(),
        ));
        match result {
            Err(RuntimeError::Invalid(message)) => {
                assert!(message.contains("AETHER_PARITY_ABLATE: unknown switch \"system-prompt\""));
                assert!(message.contains("system_prompt"));
            }
            Err(error) => panic!("unexpected startup error: {error}"),
            Ok(_) => panic!("startup accepted an unknown parity ablation"),
        }
        return;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "unknown_parity_ablation_is_a_startup_error"])
        .env("AETHER_PARITY_STARTUP_TEST", "1")
        .env("AETHER_PARITY_ABLATE", "mcp,system-prompt")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}
