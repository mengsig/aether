import json

from .wire import claude_capture, codex_request


def test_claude_capture_filters_prompt_blobs_and_lists_deferred_tools(tmp_path):
    message = {"role": "system", "content": [{"type": "text", "text": "Environment."}]}
    shape = {
        "system": [{"type": "text", "text": "Aether."}],
        "tools": [{"name": "Bash"}],
    }
    events = [
        {"type": "api-request-shape", "shapeHash": "shape", "shape": shape},
        {"type": "api-request-blob", "hash": "sys", "message": message},
        {"type": "api-request-blob", "hash": "user", "message": {"role": "user"}},
        {
            "type": "attachment",
            "attachment": {
                "type": "deferred_tools_delta",
                "addedNames": ["mcp__aether__status"],
            },
        },
        {
            "type": "api-request",
            "shapeHash": "shape",
            "tail": ["user", "sys"],
            "keep": 0,
        },
    ]
    (tmp_path / "trial.jsonl").write_text("\n".join(map(json.dumps, events)) + "\n")
    captured = claude_capture(tmp_path)
    assert captured["system"] == ["Aether."]
    assert captured["context"] == [{"role": "system", "text": ["Environment."]}]
    assert captured["tools"] == ["Bash"]
    assert captured["deferred_tools"] == ["mcp__aether__status"]


def test_codex_request_lists_namespace_tools_from_responses_lite():
    request = {
        "input": [
            {"type": "message", "role": "developer", "content": "Aether."},
            {"type": "message", "role": "user", "content": "Solve."},
            {
                "type": "additional_tools",
                "role": "developer",
                "tools": [
                    {
                        "type": "namespace",
                        "name": "functions",
                        "tools": [{"name": "exec_command"}],
                    },
                    {
                        "type": "namespace",
                        "name": "aether",
                        "tools": [{"name": "status"}],
                    },
                ],
            },
        ],
    }
    captured = codex_request(request)
    assert captured["context"] == [{"role": "developer", "text": ["Aether."]}]
    assert captured["tools"] == ["aether.status", "functions.exec_command"]
