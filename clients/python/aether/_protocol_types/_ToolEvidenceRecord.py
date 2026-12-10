# Generated from clients/protocol.schema.json by scripts/generate_clients.py.
# Do not edit: change the Rust types and regenerate.
from __future__ import annotations

from typing import Any, Literal, TypedDict
from .. import protocol as _protocol


class ToolEvidenceRecord(TypedDict, total=False):
    """
    Bounded excerpts and retrieval metadata for one recorded tool result.
    """
    arguments_preview: str | None  # optional
    artifact: _protocol.ArtifactId | None  # optional
    block_index: int
    exit_code: int | None  # optional
    is_error: bool
    key_lines: list[str]
    output_log: str | None  # optional
    result_seq: int
    tool: str | None  # optional
