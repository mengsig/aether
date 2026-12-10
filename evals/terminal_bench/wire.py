"""Extract the first inference's instructions and tool names inside a smoke container."""

import ctypes
import json
import re
import struct
from pathlib import Path

MAX_SHARD = 64 * 1024**2


def configure(trial):
    if trial.treatment.cli == "codex":
        root = Path("/dev/shm") / f"{trial.state.name}-wire"
        root.mkdir(mode=0o700)
        trial.env["CODEX_ROLLOUT_TRACE_ROOT"] = str(root)


def capture(trial):
    assert trial.auth is not None and trial.logs.is_dir()
    assert trial.treatment.cli in {"claude", "codex"}
    if trial.treatment.cli == "claude":
        home = Path(
            trial.env.get("CLAUDE_CONFIG_DIR", Path(trial.env["HOME"]) / ".claude")
        )
        project = re.sub(r"[^A-Za-z0-9]", "-", str(trial.workspace))
        evidence = claude_capture(home / "projects" / project)
    else:
        evidence = codex_capture(Path(trial.env["CODEX_ROLLOUT_TRACE_ROOT"]))
    output = trial.redact(json.dumps(evidence, indent=2, ensure_ascii=False) + "\n")
    trial.auth.verify(output)
    (trial.logs / "wire.json").write_text(output, encoding="utf-8")


def events(path):
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            if line.strip():
                yield json.loads(line)


def claude_capture(project):
    for path in sorted(project.glob("*.jsonl")):
        shapes, blobs, deferred = {}, {}, set()
        for event in events(path):
            kind = event["type"]
            if kind == "api-request-shape":
                shapes[event["shapeHash"]] = event["shape"]
            elif kind == "api-request-blob":
                blobs[event["hash"]] = event["message"]
            elif kind == "attachment":
                attachment = event["attachment"]
                if attachment["type"] == "deferred_tools_delta":
                    deferred.update(attachment.get("addedNames", ()))
                    deferred.difference_update(attachment.get("removedNames", ()))
            elif kind == "api-request":
                shape = shapes[event["shapeHash"]]
                assert event["keep"] == 0, (
                    "first request has no previously sent messages"
                )
                # The session may reference user or tool messages recorded as transcript rows.
                messages = [blobs[key] for key in event["tail"] if key in blobs]
                return {
                    "source": "Claude Code api-request-shape and api-request-blob",
                    "system": text_blocks(shape["system"]),
                    "context": instruction_messages(messages),
                    "tools": sorted(tool["name"] for tool in shape["tools"]),
                    "deferred_tools": sorted(deferred),
                    "bash_timeout_schema": next(
                        (
                            tool.get("input_schema", {})
                            .get("properties", {})
                            .get("timeout")
                            for tool in shape["tools"]
                            if tool["name"] == "Bash"
                        ),
                        None,
                    ),
                }
    raise ValueError("Claude Code session did not record a model request")


def text_blocks(content):
    if isinstance(content, str):
        return [content]
    assert isinstance(content, list), "wire message content is text or typed blocks"
    return [
        part["text"] for part in content if part.get("type") in {"text", "input_text"}
    ]


def instruction_messages(messages):
    return [
        {"role": item["role"], "text": text_blocks(item["content"])}
        for item in messages
        if item.get("role") in {"developer", "system"}
        and item.get("type", "message") == "message"
    ]


def codex_capture(root):
    for trace in sorted(root.glob("*/trace.jsonl")):
        for event in events(trace):
            payload = event["payload"]
            if payload["type"] != "inference_started":
                continue
            if event["schema_version"] != 3:
                raise ValueError("Unsupported Codex trace schema")
            request = json.loads(
                read_payload(trace.parent, payload["request_payload"], {})
            )
            return codex_request(request)
    raise ValueError("Codex rollout trace did not record a model request")


def codex_request(request):
    assert isinstance(request["input"], list)
    assert isinstance(request.get("tools", []), list)
    tools = list(request.get("tools") or [])
    for item in request["input"]:
        if item["type"] == "additional_tools":
            tools.extend(item["tools"])
    return {
        "source": "Codex rollout trace inference_started request_payload",
        "system": text_blocks(request.get("instructions") or []),
        "context": instruction_messages(request["input"]),
        "tools": sorted(tool_names(tools)),
        "deferred_tools": [],
    }


def tool_names(tools, prefix=""):
    for tool in tools:
        name = tool.get("name") or tool["type"]
        if nested := tool.get("tools"):
            yield from tool_names(nested, f"{prefix}{name}.")
        else:
            yield f"{prefix}{name}"


def read_payload(bundle, ref, shards):
    shard = ref["shard"]
    if shard is None or ref.get("capture", {}).get("status", "complete") != "complete":
        raise ValueError("Codex did not retain the full request payload")
    if shard not in shards:
        path = bundle / "payloads" / f"{shard:06d}.zst"
        shards[shard] = shard_records(decompress(path))
    pieces = shards[shard][ref["raw_payload_id"]]
    if not ref.get("parts"):
        return pieces
    fragments = json.loads(pieces)
    assert len(fragments) == len(ref["parts"]) + 1
    return (
        b"".join(
            fragment.encode() + read_payload(bundle, part, shards)
            for fragment, part in zip(fragments, ref["parts"], strict=False)
        )
        + fragments[-1].encode()
    )


def shard_records(data):
    offset, records = 0, {}
    while offset + 10 <= len(data):
        key_len, body_len = struct.unpack_from("<HQ", data, offset)
        key_start = offset + 10
        body_start = key_start + key_len
        end = body_start + body_len
        if end > len(data):
            break
        assert key_len and body_len, "empty Codex shard record"
        key = data[key_start:body_start].decode()
        assert key not in records, "duplicate Codex shard record"
        records[key] = data[body_start:end]
        offset = end
    return records


class Buffer(ctypes.Structure):
    _fields_ = [
        ("address", ctypes.c_void_p),
        ("size", ctypes.c_size_t),
        ("position", ctypes.c_size_t),
    ]


def decompress(path):
    lib = ctypes.CDLL("libzstd.so.1")
    lib.ZSTD_createDCtx.restype = ctypes.c_void_p
    lib.ZSTD_freeDCtx.argtypes = [ctypes.c_void_p]
    lib.ZSTD_freeDCtx.restype = ctypes.c_size_t
    lib.ZSTD_decompressStream.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(Buffer),
        ctypes.POINTER(Buffer),
    ]
    lib.ZSTD_decompressStream.restype = ctypes.c_size_t
    lib.ZSTD_isError.argtypes = [ctypes.c_size_t]
    lib.ZSTD_isError.restype = ctypes.c_uint
    context = lib.ZSTD_createDCtx()
    if not context:
        raise ValueError("Could not allocate Codex shard decoder")
    try:
        return decode_shard(lib, context, path)
    finally:
        lib.ZSTD_freeDCtx(context)


def decode_shard(lib, context, path):
    if path.stat().st_size > MAX_SHARD:
        raise ValueError("Oversized Codex payload shard")
    compressed = path.read_bytes()
    source = ctypes.create_string_buffer(compressed)
    chunk = ctypes.create_string_buffer(128 * 1024)
    incoming = Buffer(ctypes.addressof(source), len(compressed), 0)
    decoded = bytearray()
    while True:
        before = incoming.position
        outgoing = Buffer(ctypes.addressof(chunk), len(chunk), 0)
        result = lib.ZSTD_decompressStream(
            context, ctypes.byref(outgoing), ctypes.byref(incoming)
        )
        if lib.ZSTD_isError(result):
            raise ValueError("Invalid Codex payload shard")
        decoded.extend(chunk.raw[: outgoing.position])
        if len(decoded) > MAX_SHARD:
            raise ValueError("Oversized decoded Codex payload shard")
        if incoming.position == incoming.size and outgoing.position < outgoing.size:
            return decoded
        if incoming.position == before and not outgoing.position:
            raise ValueError("Codex payload shard did not advance")
