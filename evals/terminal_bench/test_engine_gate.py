import json

import pytest

from . import engine_gate
from .engine_gate import ModelRefused, check_codex_config_args, check_request
from .treatment import ASTRA, HAIKU, LUNA, TREATMENTS


def test_sonnet_cli_gate_accepts_only_the_pinned_model(monkeypatch):
    treatment = TREATMENTS["sonnet"]
    assert (treatment.ref, treatment.effort) == ("claude-code/claude-sonnet-5-5", "low")
    monkeypatch.setenv("TB_MODEL", treatment.model)
    executed = []
    monkeypatch.setattr(engine_gate.os, "execv", lambda *call: executed.append(call))
    args = ["-p", "--model", treatment.model]
    engine_gate.main(["claude", *args])
    binary = engine_gate.ENGINES / "claude"
    assert executed == [(binary, [str(binary), *args])]
    assert engine_gate.main(["claude", "-p", "--model", HAIKU.model]) == 2
    assert engine_gate.main(["claude", *args, "--fallback-model", HAIKU.model]) == 2
    assert len(executed) == 1


def test_frontier_gate_keeps_rpc_model_pinned():
    request = {"id": 1, "method": "thread/start", "params": {"model": ASTRA.model}}
    check_request(json.dumps(request), ASTRA)
    with pytest.raises(ModelRefused, match="expected codex/gpt-6-luna"):
        check_request(json.dumps(request), LUNA)
    request["params"]["modelProvider"] = "alternate"
    with pytest.raises(ModelRefused, match="unexpected Codex thread configuration"):
        check_request(json.dumps(request), ASTRA)


def test_vendor_prompt_overrides_are_scoped_to_the_named_ablation(monkeypatch):
    args = ["app-server", "-c", "project_doc_max_bytes=0"]
    monkeypatch.delenv("AETHER_PARITY_ABLATE", raising=False)
    with pytest.raises(ModelRefused, match="unexpected Codex configuration"):
        check_codex_config_args(args, ASTRA)
    monkeypatch.setenv("AETHER_PARITY_ABLATE", "vendor_prompt,bash_only")
    check_codex_config_args(args, ASTRA)
    with pytest.raises(ModelRefused, match="unexpected Codex configuration"):
        check_codex_config_args(args, LUNA)
    with pytest.raises(ModelRefused, match="unexpected Codex configuration"):
        check_codex_config_args(["app-server", "-c", "forced_login_method=api"], ASTRA)


def test_bash_catalog_can_change_tools_without_changing_model_metadata(
    tmp_path, monkeypatch
):
    data = tmp_path / "state" / "aether-data"
    data.mkdir(parents=True)
    home = tmp_path / "codex"
    home.mkdir()
    monkeypatch.delenv("AETHER_DATA_DIR", raising=False)
    monkeypatch.setenv("TB_TRIAL_STATE", str(data.parent))
    monkeypatch.setenv("CODEX_HOME", str(home))
    monkeypatch.setenv("AETHER_PARITY_ABLATE", "vendor_prompt,bash_only")
    baseline = {"slug": ASTRA.model, "base_instructions": "Baseline"}
    (home / "models.json").write_text(json.dumps({"models": [baseline]}))
    filtered = {
        **baseline,
        "tool_mode": "direct",
        "apply_patch_tool_type": None,
        "experimental_supported_tools": [],
        "supports_search_tool": False,
    }
    path = data / "shell-models.json"
    path.write_text(json.dumps({"models": [filtered]}))
    args = ["app-server", "-c", f"model_catalog_json={json.dumps(str(path))}"]
    check_codex_config_args(args, ASTRA)
    filtered["base_instructions"] = "Unexpected"
    path.write_text(json.dumps({"models": [filtered]}))
    with pytest.raises(ModelRefused, match="unexpected Codex configuration"):
        check_codex_config_args(args, ASTRA)
    external = [
        "app-server",
        "-c",
        f"model_catalog_json={json.dumps(str(home / 'models.json'))}",
    ]
    with pytest.raises(ModelRefused, match="config path escaped trial state"):
        check_codex_config_args(external, ASTRA)
