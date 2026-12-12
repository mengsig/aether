"""The exact engine and model used by each pilot treatment."""

from dataclasses import dataclass
from pathlib import Path

EFFORT = "low"
CODEX_AUTH_MOUNT = Path("/opt/tb-codex-auth.json")


@dataclass(frozen=True)
class Treatment:
    cli: str
    provider: str
    model: str
    effort: str = "low"

    @property
    def ref(self):
        return f"{self.provider}/{self.model}"

    def model_ref(self):
        return {"provider": self.provider, "model": self.model}


HAIKU = Treatment("claude", "claude-code", "claude-haiku-5-5")
SONNET = Treatment("claude", "claude-code", "claude-sonnet-5-5")
LUNA = Treatment("codex", "codex", "gpt-6-luna")
OPUS = Treatment("claude", "claude-code", "claude-opus-5-5", "high")
ASTRA = Treatment("codex", "codex", "gpt-6-astra", "high")
ASTRA_62 = Treatment("codex", "codex", "gpt-6.2-astra", "high")
TREATMENTS = {
    "haiku": HAIKU,
    "sonnet": SONNET,
    "luna": LUNA,
    "opus": OPUS,
    "astra": ASTRA,
    "astra-6.2": ASTRA_62,
}
MODELS = {treatment.model: treatment for treatment in TREATMENTS.values()}
