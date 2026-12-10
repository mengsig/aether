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

    @property
    def ref(self):
        return f"{self.provider}/{self.model}"

    def model_ref(self):
        return {"provider": self.provider, "model": self.model}


HAIKU = Treatment("claude", "claude-code", "claude-haiku-5-5")
LUNA = Treatment("codex", "codex", "gpt-6-luna")
TREATMENTS = {"haiku": HAIKU, "luna": LUNA}
MODELS = {treatment.model: treatment for treatment in TREATMENTS.values()}
