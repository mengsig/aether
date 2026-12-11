"""The arms of the release bench: which harness drives which model, and the guards around it.

An arm is one harness on one model tier. Every model tier has a native arm
(the plain CLI, the drift reference) and two Aether arms that differ only in
the binary: `old` (the last release) and `new` (the candidate). A history run
adds Aether arms named by a release tag, such as `haiku/v1.0.0`, each on that
release's binary. The optional Archon arms queue the task on a private Archon:
`archon-old` runs the last Archon release over the old Aether binary,
`archon-new` the Archon candidate over the candidate Aether binary.
No arm passes a spend, token, turn or time budget into the harness it measures:
the bench measures accuracy, not accuracy within a budget. Every arm of a tier
runs under the same runaway spend guard (release_bench_spend) and the same hang
guard (the trial timeout), both enforced from outside the harness. Every arm also
installs a limit on the model-calling agents a trial runs at once, the figure its
budget reservation assumes.
"""
import re

from harness_bench_config import COMMON_SUFFIX, SOLO_SUFFIX
from harness_bench_treatments import lower_tier_conditions
from release_bench_spend import DELEGATION_AGENTS, RUNAWAY_FACTOR, guard_allowance_usd

MODELS = ("haiku", "luna", "sol")
# Every agent of a tier's arms runs at its effort: the native CLI, the Aether lead and Archon's agents.
TIER_EFFORT = {"haiku": "low", "luna": "low", "sol": "medium"}
HARNESSES = ("native", "old", "new")
DIRECT_API = "direct-api"
DIRECT_API_PROVIDERS = {"haiku": "anthropic", "luna": "openai-responses", "sol": "openai-responses"}
# Records of earlier runs name a second native arm this way: it ran without --max-budget-usd, which makes
# Claude Code tell the model its spend. The native arm now omits the flag too, so this is an alias.
NATIVE_NO_BUDGET = "native-nobudget"
# Switch sets that each get an opt-in arm on both candidates: `new-<name>` and `archon-new-<name>`.
CANDIDATE_SWITCHES = {"freehand": ("vendor_prompt", "bash_only"), "noprompt": ("vendor_prompt",)}
ARCHON_ABLATIONS = {f"archon-new-{name}": switches for name, switches in CANDIDATE_SWITCHES.items()}
ARCHON_HARNESSES = ("archon-old", "archon-new", *ARCHON_ABLATIONS)
# Runs recorded before Archon had two sides name the candidate side `archon`.
LEGACY_ARCHON = "archon"
# Condition keys that would hand the harness under test a budget or limit of its own; no arm may carry one.
HARNESS_BUDGET_KEYS = ("budget", "budget_usd", "max_budget_usd", "max_turns", "deadline", "timeout")
CONDITION_KEYS = {model: (f"native-{model}-{effort}", f"aether-single-{model}-{effort}")
                  for model, effort in TIER_EFFORT.items()}
RELEASE_LABEL = re.compile(r"v\d+\.\d+\.\d+")
# Explicit opt-in treatments on the candidate Aether daemon.
ABLATION_ENV = "AETHER_PARITY_ABLATE"
ABLATIONS = {"new-no-sysprompt": ("system_prompt",), "new-no-envelope": ("envelope",), "new-no-mcp": ("mcp",),
             "new-no-compact": ("compaction",), "new-approval-never": ("approval",),
             "new-bare": ("system_prompt", "envelope", "mcp", "compaction", "approval"),
             # Claude launch tuning, with the native tool restrictions and containment retained.
             "new-launch-off": ("native_tools", "settings", "engine_env"),
             "new-all-off": ("native_tools", "settings", "engine_env", "system_prompt", "envelope", "mcp"),
             **{f"new-{name}": switches for name, switches in CANDIDATE_SWITCHES.items()}, **ARCHON_ABLATIONS}
ARCHON_REVIEWS = ("none", "standard", "strict")
# Archon runs its own reviewers on the arm's model, under the same guards as every other arm of the tier.
# `adaptive` by default: `direct` escalates risky work (migrations, concurrency) rather than doing it.
ARCHON_DEFAULTS = {"pipeline": "adaptive", "review": "standard"}
# A reviewed Archon stage must delegate its reviewer, so the work-alone rule names that one exception.
REVIEWED_SOLO_SUFFIX = COMMON_SUFFIX + (
    " Do the work yourself, without sub-agents; the only agent you may start is the reviewer your stage requires.")


def is_release_label(harness):
    """Whether `harness` names an extra Aether release binary of a history run, such as `v1.0.0`."""
    return RELEASE_LABEL.fullmatch(harness) is not None


def is_ablation(harness):
    """Whether `harness` runs the candidate with parity ablation switches."""
    return harness in ABLATIONS


def is_archon(harness):
    """Whether `harness` runs the task through Archon."""
    return harness in ARCHON_HARNESSES or harness == LEGACY_ARCHON


def archon_side(harness):
    """"old" or "new": the side whose Archon and Aether binaries an Archon arm runs."""
    assert is_archon(harness), f"{harness!r} is not an Archon arm"
    return "old" if harness == "archon-old" else "new"


def is_native(harness):
    """Whether `harness` is the plain CLI, with or without the bench's budget flag."""
    return harness in ("native", NATIVE_NO_BUDGET)


def known_harness(harness):
    return (harness == DIRECT_API or is_native(harness) or harness in HARNESSES or is_archon(harness)
            or is_release_label(harness) or is_ablation(harness))


def arm_key(model, harness):
    assert model in MODELS, f"unknown model tier {model!r}"
    assert known_harness(harness), f"unknown harness {harness!r}"
    return f"{model}/{harness}"


def agent_cap(harness, allow_delegation, reviewed=False):
    """Model-calling agents one trial of the arm may run at once: the limit the arm installs and the budget reserves.

    Aether's turn scheduler counts every agent, Archon's orchestrator included, and an Archon
    stage under review (`reviewed`) its reviewer too. The native CLIs limit only subagents,
    and to no fewer than one, so a native trial may run two."""
    assert known_harness(harness), f"unknown harness {harness!r}"
    assert not reviewed or is_archon(harness), "only Archon arms run reviewers"
    delegates = DELEGATION_AGENTS if allow_delegation else 0
    if is_native(harness):
        return 1 + max(1, delegates)
    return 1 + delegates + (1 if is_archon(harness) else 0) + (1 if reviewed else 0)


def _condition(model, harness, allow_delegation):
    native_key, aether_key = CONDITION_KEYS[model]
    conditions = lower_tier_conditions(COMMON_SUFFIX if allow_delegation else SOLO_SUFFIX)
    condition = dict(conditions[native_key if is_native(harness) else aether_key])
    cap = agent_cap(harness, allow_delegation)
    if is_native(harness):
        if model == "haiku":
            condition["native_env"] = {"CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS": str(cap - 1)}
        else:
            # Codex reads the subagent limit from a different table under each multi-agent version.
            condition["codex_config"] = ["-c", f"agents.max_concurrent_threads_per_session={cap - 1}",
                                         "-c", f"features.multi_agent_v2.max_concurrent_threads_per_session={cap - 1}"]
        return condition
    condition["max_concurrent_turns"] = cap
    return condition


def _archon_arm(key, model, harness, allow_delegation, archon_options, allowance):
    """An Archon arm: its side's Archon over its side's Aether, the arm's model at its tier's effort for every agent."""
    options = {**ARCHON_DEFAULTS, **(archon_options or {})}
    unknown = sorted(set(options) - set(ARCHON_DEFAULTS))
    assert not unknown, f"unknown Archon options {unknown}"
    assert options["review"] in ARCHON_REVIEWS, f"unknown Archon review family {options['review']!r}"
    assert options["pipeline"], "an Archon arm has a pipeline"
    _, aether_key = CONDITION_KEYS[model]
    model_ref = lower_tier_conditions(SOLO_SUFFIX)[aether_key]["model"]
    reviewed = options["review"] != "none"
    cap = agent_cap(harness, allow_delegation, reviewed)
    side = archon_side(harness)
    return {"key": key, "model": model, "harness": harness, "binary_role": side, "archon_role": side,
            "max_agents": cap, "allowance_usd": allowance,
            "condition": {"kind": "archon", "model": model_ref, "effort": TIER_EFFORT[model],
                          "max_concurrent_turns": cap, "pipeline": options["pipeline"],
                          "review": options["review"], "suffix": _archon_suffix(allow_delegation, reviewed)}}


def _archon_suffix(allow_delegation, reviewed):
    """The work-alone instruction, which under review still lets the stage delegate its own reviewer."""
    if allow_delegation:
        return COMMON_SUFFIX
    return REVIEWED_SOLO_SUFFIX if reviewed else SOLO_SUFFIX


def build_arm(model, harness, allow_delegation=False, archon_options=None, runaway_factor=RUNAWAY_FACTOR):
    """One arm's treatment; `allow_delegation` drops the work-alone instruction for the delegation slice.

    `archon_options` ({"pipeline", "review"}) shape the Archon arms only. Every arm of a tier gets the
    same runaway spend guard, `runaway_factor` times the tier allowance, and no budget of its own."""
    key = arm_key(model, harness)
    assert harness != NATIVE_NO_BUDGET or model == "haiku", "only Claude Code takes the budget flag"
    allowance = guard_allowance_usd(model, runaway_factor)
    arm = (_archon_arm(key, model, harness, allow_delegation, archon_options, allowance) if is_archon(harness)
           else _harness_arm(key, model, harness, allow_delegation, allowance))
    if is_ablation(harness):
        assert arm["binary_role"] == "new", "ablations run on the candidate Aether"
        arm["condition"]["ablate"] = list(ABLATIONS[harness])
    assert not set(arm["condition"]) & set(HARNESS_BUDGET_KEYS), f"{key} hands its harness a budget"
    assert arm["allowance_usd"] == allowance, "every arm of a tier runs under the same runaway guard"
    return arm


def _harness_arm(key, model, harness, allow_delegation, allowance):
    """A native or Aether arm: the plain CLI, or one Aether binary driving the tier's model."""
    condition = _condition(model, harness, allow_delegation)
    assert condition["effort"] == TIER_EFFORT[model], "every arm of a tier runs at the tier's effort"
    binary_role = None if is_native(harness) else harness
    if is_ablation(harness):
        binary_role = "new"
    if harness == DIRECT_API:
        engine, model_name = condition["model"].split("/", 1)
        assert engine in ("claude-code", "codex") and model_name, "the API arm mirrors the tier's engine model"
        condition.update(model=f"{DIRECT_API_PROVIDERS[model]}/{model_name}", direct_api=True)
        binary_role = "new"
    assert (binary_role is None) == condition["kind"].startswith("native-"), "only Aether arms name a binary"
    return {"key": key, "model": model, "harness": harness, "binary_role": binary_role,
            "max_agents": agent_cap(harness, allow_delegation), "allowance_usd": allowance,
            "condition": condition}


def parse_arms(text, archon_sides=()):
    """Arm keys from "haiku/native,sol/new" or the shorthands "all" and a bare model tier.

    `archon_sides` ("old", "new") are the sides whose Archon binary the run was given: the
    shorthands add their arms, and an explicit Archon arm of a side not given is refused.
    `<model>/archon` is the candidate side, `<model>/archon-new`."""
    sides = tuple(archon_sides)
    assert set(sides) <= {"old", "new"}, f"unknown Archon sides {sides}"
    archon_arms = [f"archon-{side}" for side in ("old", "new") if side in sides]
    keys = []
    for item in (part.strip() for part in text.split(",") if part.strip()):
        if item == "all":
            keys += [arm_key(model, harness) for model in MODELS for harness in (*HARNESSES, *archon_arms)]
        elif item in MODELS:
            keys += [arm_key(item, harness) for harness in (*HARNESSES, *archon_arms)]
        else:
            model, _, harness = item.partition("/")
            harness = "archon-new" if harness == LEGACY_ARCHON else harness
            if is_archon(harness) and archon_side(harness) not in sides:
                raise ValueError(f"arm {item!r} needs --archon-{archon_side(harness)}")
            keys.append(arm_key(model, harness))
    unique = list(dict.fromkeys(keys))
    if not unique:
        raise ValueError(f"no arms selected by {text!r}")
    return unique
