# Generated from clients/protocol.schema.json by scripts/generate_clients.py.
# Do not edit: change the Rust types and regenerate.
from __future__ import annotations

from typing import Any, Literal, TypedDict
from .. import protocol as _protocol


class ToolEvidence(TypedDict, total=False):
    """
    Tool results extracted from folded history by the harness.
    """
    omitted_results: int
    results: list[_protocol.ToolEvidenceRecord]
