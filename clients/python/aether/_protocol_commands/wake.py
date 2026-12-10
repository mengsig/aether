# Generated from clients/protocol.schema.json by scripts/generate_clients.py.
# Do not edit: change the Rust types and regenerate.
from __future__ import annotations

from ..protocol import (
    AgentId,
    Any,
)

def wake(*, agent: AgentId, message: str | None = None) -> dict[str, Any]:
    """Bring a failed agent back in place, with its history and context:
    it becomes Ready and reachable again under the same id. Additive in
    protocol 8; older daemons refuse the tag as unknown. From 1.5.4 a
    completed agent is reopened too, on a new task.
    """
    frame: dict[str, Any] = {"cmd": "wake"}
    frame["agent"] = agent
    if message is not None:
        frame["message"] = message
    return frame
