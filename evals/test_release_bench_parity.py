"""The native-parity study: ablation arms, the "Aether >= native within noise" verdict and input capture."""
import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path

import harness_bench
import release_bench
import release_bench_archon
import release_bench_trial
from harness_bench_config import scrub_session_env
from release_bench import _verdict_json
from release_bench_arms import ABLATION_ENV, build_arm, parse_arms
from release_bench_capture import CAPTURE_TASK_ENV, capture_env, wants_capture
from release_bench_outcomes import PARITY_MIN_TRIALS, native_parity, native_parity_line, parity_shortfall
from release_bench_parity import ablation_lines, command_ablation, failure_lines
from release_bench_pool import schedule
from release_bench_report import NATIVE_REFERENCE_NOTE, aether_verdict, render
from release_bench_trial import infra_error
from release_bench_wire import behaviour_table, session_dir, treatment_table, trial_wire
from test_release_bench_shared import MODELS, matrix, plan, rec

NATIVE_AND_NEW = ("haiku/native", "haiku/old", "haiku/new")
VARIANT_SWITCHES = {"freehand": ["vendor_prompt", "bash_only"], "noprompt": ["vendor_prompt"]}


class AblationArmTests(unittest.TestCase):
    def test_an_ablation_arm_runs_the_candidate_with_its_switches(self):
        arm = build_arm("luna", "new-no-mcp")
        self.assertEqual((arm["binary_role"], arm["condition"]["ablate"]), ("new", ["mcp"]))
        self.assertEqual(build_arm("haiku", "new-bare")["condition"]["ablate"],
                         ["system_prompt", "envelope", "mcp", "compaction", "approval"])
        self.assertNotIn("ablate", build_arm("haiku", "new")["condition"])
        self.assertEqual(parse_arms("haiku/new-no-sysprompt"), ["haiku/new-no-sysprompt"])
        self.assertEqual(ABLATION_ENV, "AETHER_PARITY_ABLATE")

    def test_the_launch_path_arms_name_their_switches(self):
        launch = build_arm("haiku", "new-launch-off")["condition"]["ablate"]
        self.assertEqual(launch, ["native_tools", "settings", "engine_env"])
        every = build_arm("haiku", "new-all-off")["condition"]["ablate"]
        self.assertEqual(sorted(set(every) - set(launch)), ["envelope", "mcp", "system_prompt"])

    def test_the_native_arm_is_budget_free_and_the_old_second_native_arm_is_an_alias(self):
        native = build_arm("haiku", "native")
        self.assertNotIn("max_budget_usd", native["condition"])
        self.assertEqual(native["allowance_usd"], build_arm("haiku", "new")["allowance_usd"])
        self.assertIsNone(native["binary_role"])
        bare = build_arm("haiku", "native-nobudget")
        self.assertEqual(bare["condition"], native["condition"])
        with self.assertRaises(AssertionError):
            build_arm("luna", "native-nobudget")
        self.assertEqual(infra_error({"workflow_status": "failed"}, "native-nobudget"),
                         infra_error({"workflow_status": "failed"}, "native"))

    def test_an_unknown_ablation_is_refused(self):
        with self.assertRaises(AssertionError):
            build_arm("haiku", "new-no-everything")

    def test_candidate_variants_are_opt_in_and_use_the_same_candidates_and_effort(self):
        for tier, effort in (("haiku", "low"), ("sol", "medium")):
            for baseline in ("new", "archon-new"):
                for variant, switches in VARIANT_SWITCHES.items():
                    with self.subTest(tier=tier, baseline=baseline, variant=variant):
                        harness = f"{baseline}-{variant}"
                        key = f"{tier}/{harness}"
                        self.assertEqual(parse_arms(key, ("new",)), [key])
                        self.assertNotIn(key, parse_arms(tier, ("new",)))
                        self.assertNotIn(key, parse_arms("all", ("old", "new")))
                        arm = build_arm(tier, harness, allow_delegation=True)
                        self.assertEqual(arm["condition"].pop("ablate"), switches)
                        self.assertEqual(arm["condition"]["effort"], effort)
                        expected = build_arm(tier, baseline, allow_delegation=True)
                        self.assertEqual(arm, {**expected, "key": key, "harness": harness})
        for variant in VARIANT_SWITCHES:
            with self.assertRaisesRegex(ValueError, "needs --archon-new"):
                parse_arms(f"sol/archon-new-{variant}", ("old",))

    def test_v3_dry_run_plans_each_variant_arm_and_its_controls_for_each_tier(self):
        harnesses = {"freehand": ("new", "new-freehand", "archon-new", "archon-new-freehand"),
                     "noprompt": ("native", "new", "new-noprompt", "archon-new", "archon-new-noprompt")}
        for variant, names in harnesses.items():
            with self.subTest(variant=variant):
                self._assert_dry_run_plans([f"{tier}/{name}" for tier in ("haiku", "sol") for name in names])

    def _assert_dry_run_plans(self, keys):
        argv = ["run", "--set", "v3", "--old", "/unused/old", "--new", "/unused/new",
                "--archon-new", "/unused/archon", "--arms", ",".join(keys), "--repeats", "2",
                "--run-memory", "4G", "--dry-run"]
        output = io.StringIO()
        with (unittest.mock.patch.object(release_bench, "_run_exclusively") as run,
              unittest.mock.patch.object(release_bench, "schedule", wraps=schedule) as planner,
              contextlib.redirect_stdout(output)):
            self.assertEqual(release_bench.main(argv), 0)
        run.assert_not_called()
        planner.assert_called_once()
        tasks, planned, repeats, seed = planner.call_args.args
        self.assertEqual((len(tasks), planned, repeats), (20, keys, 2))
        order = schedule(tasks, planned, repeats, seed)
        self.assertCountEqual(order, [(task, repeat, key) for task in tasks for repeat in range(2) for key in keys])
        self.assertIn(f"20 tasks x 2 repeats = 40 blocks, {40 * len(keys)} trials", output.getvalue())

    def test_variant_env_is_passed_once_to_each_harness_and_stripped_from_controls(self):
        context = {"timeout": 1, "binaries": {"new": sys.executable}, "archon_bins": {"new": "/fake-archon"},
                   "price_manifest": {"price_table": {}}}
        extra_env = {"AETHER_ENGINE_SCOPE": "0"}
        mock = unittest.mock
        with (tempfile.TemporaryDirectory() as directory,
              mock.patch.dict(os.environ, {ABLATION_ENV: "approval", "AETHER_TOKEN": "ambient"}),
              mock.patch.object(release_bench_trial, "_guard") as guard,
              mock.patch.object(release_bench_trial, "wants_capture", return_value=False),
              mock.patch.object(release_bench_trial, "price_of", return_value={}),
              mock.patch.object(harness_bench, "install_claude_receipt_proxy", return_value=None),
              mock.patch.object(harness_bench, "start_daemon", side_effect=OSError("fixture daemon")) as daemon,
              mock.patch.object(harness_bench, "stop_daemon", return_value=None),
              mock.patch.object(release_bench_trial, "run_native_trial") as native,
              mock.patch.object(release_bench_archon, "archon") as archon,
              mock.patch.object(release_bench_archon, "enqueue", side_effect=release_bench_archon.ArchonError(
                  "fixture stops before queueing"))):
            guard.return_value.__enter__.return_value = mock.Mock(allowance_usd=5, peak_usd=0, tripped=None)
            expected_env = {"new-freehand": "vendor_prompt,bash_only", "new": None, "new-no-mcp": "mcp",
                            "archon-new-freehand": "vendor_prompt,bash_only", "archon-new": None,
                            "new-noprompt": "vendor_prompt", "archon-new-noprompt": "vendor_prompt",
                            "native": None}
            for harness, expected in expected_env.items():
                with self.subTest(harness=harness):
                    daemon.reset_mock()
                    archon.reset_mock()
                    trial_dir = Path(directory, harness)
                    trial_dir.mkdir()
                    result = {}
                    release_bench_trial._guarded_solve(build_arm("haiku", harness), "task", directory,
                                                       str(trial_dir), context, result, "marker", extra_env)
                    if harness == "native":
                        native.assert_called_once()
                        launch_envs = [native.call_args.kwargs["extra_env"]]
                    elif harness.startswith("archon-"):
                        commands = [(call.args[2][:2], call.args[1]) for call in archon.call_args_list]
                        self.assertEqual([args for args, _ in commands], [["setup", "--json"], ["daemon", "run"],
                                                                          ["daemon", "stop"]])
                        launch_envs = [env for _, env in commands]
                    else:
                        daemon.assert_called_once()
                        launch_envs = [daemon.call_args.args[1]]
                    for env in launch_envs:
                        self.assertEqual(env.get(ABLATION_ENV), expected)
                        self.assertNotIn("AETHER_TOKEN", env)
                    if harness != "native":
                        self.assertIn(ABLATION_ENV, result["env_isolation"]["stripped_vars"])
            self.assertEqual(os.environ[ABLATION_ENV], "approval")
        self.assertEqual(extra_env, {"AETHER_ENGINE_SCOPE": "0"})


def native_and_new(native, new, tasks=PARITY_MIN_TRIALS):
    return matrix({"haiku/native": native, "haiku/new": new}, tasks=tasks)


class NativeParityTests(unittest.TestCase):
    def test_aether_level_with_native_on_enough_trials_passes(self):
        result = native_parity(native_and_new(lambda i: i % 2 == 0, lambda i: i % 2 == 0), "haiku")
        self.assertEqual((result["status"], result["reasons"]), ("PASS", []))
        line = native_parity_line(result)
        for part in ("Aether >= native within noise: PASS", "new - native +0.0%", "lower bound +0.0%",
                     "200 paired trials"):
            self.assertIn(part, line)

    def test_a_small_sample_with_a_large_gap_fails(self):
        result = native_parity(native_and_new(lambda i: i < 6, lambda i: i < 2, tasks=10), "haiku")
        self.assertEqual(result["status"], "FAIL")
        point, low, high = result["comparison"]["pass"]
        self.assertAlmostEqual(point, -0.4)
        self.assertLess(low, -0.10)
        self.assertEqual(len(result["reasons"]), 2)
        line = native_parity_line(result)
        for part in ("Aether >= native within noise: FAIL", "new - native -40.0%", "10 paired trials"):
            self.assertIn(part, line)

    def test_a_bound_at_or_below_the_margin_fails_even_when_the_interval_covers_zero(self):
        # 10 points fewer passes with much disagreement: the old "upper bound below 0" rule passed this.
        result = native_parity(native_and_new(lambda i: i % 10 < 5, lambda i: i % 10 in (0, 1, 5, 6)), "haiku")
        self.assertLess(result["comparison"]["pass"][1], -0.10)
        self.assertEqual(result["reasons"], ["the lower bound is not above -10%"])

    def test_an_inconclusive_comparison_is_a_failure(self):
        tie = native_and_new(lambda i: True, lambda i: True, tasks=PARITY_MIN_TRIALS - 1)
        self.assertEqual(native_parity(tie, "haiku")["status"], "FAIL")
        empty = native_parity([], "luna")
        self.assertEqual(empty["status"], "FAIL")
        self.assertIn("no task was counted", native_parity_line(empty))

    def test_below_native_fails_the_aether_release_even_when_the_gate_passes(self):
        outcomes = {"haiku/native": lambda i: i < 180, "haiku/old": lambda i: i < 60, "haiku/new": lambda i: i < 60}
        report = render(matrix(outcomes, tasks=200), ["- header"], MODELS, {}, plan(NATIVE_AND_NEW, tasks=200))
        self.assertEqual(report["verdicts"]["haiku"]["verdict"], "PASS")
        self.assertEqual(report["products"]["aether"], "FAIL")
        self.assertIn("haiku: Aether >= native within noise: FAIL", report["text"])

    def test_the_report_names_the_native_reference_and_its_guards(self):
        outcomes = {"haiku/native": lambda i: i < 180, "haiku/old": lambda i: i < 180, "haiku/new": lambda i: i < 180}
        text = render(matrix(outcomes, tasks=200), ["- header"], MODELS, {}, plan(NATIVE_AND_NEW, tasks=200))["text"]
        self.assertEqual(text.count(NATIVE_REFERENCE_NOTE), 2, "the parity section and the drift section both name it")
        self.assertIn("without --max-budget-usd", NATIVE_REFERENCE_NOTE)
        self.assertIn("external guards", NATIVE_REFERENCE_NOTE)
        self.assertIn("## Guard trips", text)
        self.assertIn("| haiku/new | 0 | 0 |", text)

    def test_excluded_candidate_failures_cannot_pass_the_release(self):
        outcomes = {"haiku/native": lambda i: True, "haiku/old": lambda i: i < 190, "haiku/new": lambda i: i < 190}
        records = matrix(outcomes, tasks=220)
        expected = plan(NATIVE_AND_NEW, tasks=220)
        excluded = records[-20:]
        for item in excluded:
            item["infra_error"] = "provider outage"
        report = render(records, [], MODELS, {}, expected)
        verdict = _verdict_json(report, report["overall"], None)
        parity = verdict["native_parity"]["haiku"]
        self.assertEqual(parity["pairs"], 200)
        self.assertGreater(parity["pass"][1], -0.10)
        self.assertEqual(parity["status"], "INCONCLUSIVE")
        self.assertEqual(verdict["models"]["haiku"]["verdict"], "INCONCLUSIVE")
        self.assertEqual(verdict["products"]["aether"], "INCONCLUSIVE")
        self.assertEqual(verdict["overall"], "INCONCLUSIVE")
        self.assertEqual(verdict["incomplete"], ["haiku/new has 20 infrastructure exclusion(s) to rerun"])
        self.assertIn("# Release bench: INCONCLUSIVE", report["text"])
        for item in excluded:
            item["infra_error"] = None
        complete = render(records, [], MODELS, {}, expected)
        self.assertEqual(complete["verdicts"]["haiku"]["verdict"], "PASS")
        self.assertEqual(complete["overall"], "FAIL")

    def test_a_missing_reference_cell_and_an_excluded_cell_can_be_recovered(self):
        expected = plan(NATIVE_AND_NEW, tasks=200)
        records = matrix(dict.fromkeys(NATIVE_AND_NEW, lambda i: True), tasks=200)
        native = records.pop(0)
        missing = render(records, [], MODELS, {}, expected)
        self.assertEqual(missing["verdicts"]["haiku"]["verdict"], "PASS")
        self.assertEqual(missing["overall"], "INCONCLUSIVE")
        self.assertEqual(missing["native_parity"]["haiku"]["comparison"]["pairs"], 199)
        records.append({**native, "infra_error": "provider outage"})
        excluded = render(records, [], MODELS, {}, expected)
        self.assertEqual(excluded["overall"], "INCONCLUSIVE")
        self.assertIn("haiku/native has 1 infrastructure exclusion", excluded["text"])
        records[-1] = native
        complete = render(records, [], MODELS, {}, expected)
        self.assertEqual(complete["gaps"], [])
        self.assertEqual(complete["overall"], "PASS")

    def test_a_historical_report_names_its_budgeted_reference(self):
        records = matrix({"haiku/native": lambda i: True, "haiku/new": lambda i: True})
        text = render(records, ["- header"], MODELS, {}, plan(NATIVE_AND_NEW), native_reference="legacy")["text"]
        self.assertIn("Historical native reference", text)
        self.assertNotIn(NATIVE_REFERENCE_NOTE, text)

    def test_the_verdict_combines_the_gate_and_the_native_parity(self):
        met, failed = {"status": "PASS"}, {"status": "FAIL"}
        passed = {"haiku": {"verdict": "PASS"}}
        self.assertEqual(aether_verdict(passed, {"haiku": met}), "PASS")
        self.assertEqual(aether_verdict(passed, {"haiku": failed}), "FAIL")
        self.assertEqual(aether_verdict(passed, {}), "FAIL", "a gate without a native arm cannot pass")
        self.assertEqual(aether_verdict({}, {"haiku": met}), "INCONCLUSIVE")
        self.assertIsNone(aether_verdict({}, {}))

    def test_a_matrix_too_small_to_pass_is_named_before_the_run(self):
        arms = ["haiku/native", "haiku/new", "luna/new"]
        self.assertEqual(parity_shortfall(arms, 110, 2), [])
        [warning] = parity_shortfall(arms, 20, 2)
        self.assertIn("haiku: 40 trials per arm", warning)
        self.assertIn("--repeats 10", warning)


class FailureTableTests(unittest.TestCase):
    def test_timeouts_are_counted_apart_from_wrong_answers(self):
        records = [rec("t-0", "haiku/new", False, load_at_start=12.0),
                   rec("t-1", "haiku/new", False, workflow="timeout", load_at_start=40.0),
                   rec("t-2", "haiku/new", False, harness_failure="crash", load_at_start=20.0),
                   rec("t-3", "haiku/new", True, load_at_start=8.0),
                   rec("t-4", "haiku/new", False, infra_error="outage")]
        row = failure_lines(records, ["haiku/new"])[2]
        self.assertEqual(row, "| haiku/new | 3 | 1 | 1 | 1 | 16.0 [40.0] |")


class AblationTableTests(unittest.TestCase):
    def test_release_report_and_verdict_pair_each_variant_arm_with_its_candidate(self):
        pairs = {f"{tier}/{baseline}-{variant}": f"{tier}/{baseline}" for tier in ("haiku", "sol")
                 for baseline in ("new", "archon-new") for variant in VARIANT_SWITCHES}
        arms = [*pairs, *dict.fromkeys(pairs.values())]
        records = matrix(dict.fromkeys(arms, lambda i: i == 0), tasks=2)
        records = [dict(item, infra_error="outage") if item["arm"] in pairs and item["task"] == "task-1" else item
                   for item in records]
        report = render(records, [], ("haiku", "sol"), {}, plan(arms, tasks=2))
        verdict = _verdict_json(report, report["overall"], None)
        self.assertEqual(set(verdict["ablations"]), set(pairs))
        for arm, reference in pairs.items():
            result = verdict["ablations"][arm]
            self.assertEqual((result["reference"], result["comparison"]["pairs"], result["comparison"]["pass"][0]),
                             (reference, 1, 0.0))
            row = result["summary"]
            self.assertEqual((row["pass"][0], row["cost_mean"], row["median_seconds"]), (1.0, 0.01, 10))
            self.assertIn(f"| {arm} | 2 / 2 | 1 | 0 | 0 | 100%", report["text"])
            self.assertIn(f"({arm} vs {reference}, 1 tasks, 1 pairs)", report["text"])

    def test_standalone_ablation_report_includes_sol_and_the_archon_reference(self):
        variants = [f"sol/{baseline}-{variant}" for baseline in ("new", "archon-new") for variant in VARIANT_SWITCHES]
        arms = ("sol/new", "sol/archon-new", *variants)
        records = matrix(dict.fromkeys(arms, lambda i: i == 0), tasks=2)
        with tempfile.TemporaryDirectory() as directory, unittest.mock.patch("builtins.print"):
            root = Path(directory)
            (root / "results.jsonl").write_text("".join(json.dumps(item) + "\n" for item in records))
            command_ablation(root, [root])
            report = (root / "ablation.md").read_text()
        self.assertIn("| vs sol/new | vs sol/archon-new | Cost / trial |", report)
        for arm in variants:
            self.assertIn(f"| {arm} | 2 / 2 | 50%", report)

    def test_each_arm_is_compared_with_both_native_arms(self):
        records = matrix({"haiku/native": lambda i: True, "haiku/native-nobudget": lambda i: i < 8,
                          "haiku/new": lambda i: i < 6}, tasks=10)
        lines = ablation_lines(records, "haiku")
        self.assertIn("| vs haiku/native-nobudget | vs haiku/native | vs haiku/new |", "\n".join(lines))
        shipped = next(line for line in lines if line.startswith("| haiku/new |"))
        self.assertIn("-20.0%", shipped)
        self.assertIn("-40.0%", shipped)
        self.assertIn("LB ", shipped)


class SessionScrubTests(unittest.TestCase):
    SESSION = {"CLAUDECODE": "1", "CLAUDE_CODE_SESSION_ID": "s", "CLAUDE_EFFORT": "high", "ARCHON_SOCKET": "a",
               "AETHER_ENGINE_AGENT": "agt", "CARGO_TARGET_DIR": "/t", "TMP": "/t", "BASH_MAX_TIMEOUT_MS": "1"}
    USER = {"PATH": "/bin", "HOME": "/h", "CLAUDE_CONFIG_DIR": "/c", "CLAUDE_CODE_OAUTH_TOKEN": "keep",
            "CLAUDE_CODE_USE_BEDROCK": "1", "CLAUDE_CODE_USE_VERTEX": "1", "AWS_PROFILE": "bench",
            "CLAUDE_CODE_ENABLE_TELEMETRY": "1", "AETHER_LOG": "debug", "TMPDIR": "/var/tmp"}

    def test_a_launching_sessions_variables_are_removed(self):
        env = {**self.SESSION, **self.USER}
        self.assertEqual(scrub_session_env(env), sorted(self.SESSION))
        self.assertEqual(env, self.USER)

    def test_outside_a_session_the_users_own_settings_stay(self):
        env = {**self.USER, "CARGO_TARGET_DIR": "/t", "TMP": "/t", "BASH_MAX_TIMEOUT_MS": "1"}
        before = dict(env)
        self.assertEqual(scrub_session_env(env), [])
        self.assertEqual(env, before)


class WireTests(unittest.TestCase):
    def test_a_session_file_gives_the_treatment_and_the_tool_calls(self):
        shape = {"type": "api-request-shape",
                 "shape": {"tools": [{"name": "Bash"}, {"name": "mcp__aether__delegate"}]}}
        usage = {"input_tokens": 2, "output_tokens": 5}
        reply = {"type": "assistant", "message": {"id": "m1", "usage": usage, "content": [
            {"type": "tool_use", "id": "t1", "name": "Bash"}]}}
        events = [shape, reply, reply,
                  {"type": "attachment", "attachment": {"type": "budget_usd"}},
                  {"type": "attachment", "attachment": {"type": "deferred_tools_delta", "addedNames": ["WebFetch"]}},
                  {"type": "api-request-blob", "message": {"role": "user", "content": "--- Aether [X] ---"}}]
        record = {**rec("t-0", "haiku/new", True), "seconds": 10.0}
        with tempfile.TemporaryDirectory() as root, unittest.mock.patch("release_bench_wire.PROJECTS", Path(root)):
            folder = session_dir("/w/a.b--r0")
            self.assertEqual(folder.name, "-w-a-b--r0")
            folder.mkdir()
            (folder / "s.jsonl").write_text("".join(json.dumps(event) + "\n" for event in events))
            line = trial_wire({**record, "cost_usd": 0.1}, "/w/a.b--r0")
            missing = trial_wire(record, "/w/never-ran")
        self.assertEqual((line["mcp_tools"], line["web_fetch"], line["budget_notes"], line["envelope"]),
                         (1, True, 1, True))
        self.assertEqual((line["responses"], line["tool_calls"], line["tools_used"]), (1, 1, {"Bash": 1}))
        self.assertEqual(missing["sessions"], [])
        self.assertIn("| haiku/new | 1/1 | 1/1 |", treatment_table([line], ["haiku/new"])[2])
        self.assertIn("| haiku/new | 1 | 1.0 | 1.0 | 1.0 |", behaviour_table([line], ["haiku/new"])[2])


class CaptureTests(unittest.TestCase):
    def test_only_the_chosen_tasks_first_repeat_is_captured(self):
        with unittest.mock.patch.dict(os.environ, {CAPTURE_TASK_ENV: "bundle-1"}):
            self.assertTrue(wants_capture("/x/bundle-1--haiku-new--r0"))
            self.assertFalse(wants_capture("/x/bundle-1--haiku-new--r1"))
            self.assertFalse(wants_capture("/x/bundle-10--haiku-new--r0"))
        with unittest.mock.patch.dict(os.environ, {CAPTURE_TASK_ENV: ""}):
            self.assertFalse(wants_capture("/x/anything"))

    def test_the_shim_runs_the_real_program_and_records_no_secret(self):
        with tempfile.TemporaryDirectory() as root:
            real = Path(root, "real")
            real.write_text("#!/bin/sh\ncat\necho \"args $#\"\n")
            real.chmod(0o755)
            trial = Path(root, "t--haiku-new--r0")
            trial.mkdir()
            with unittest.mock.patch("shutil.which", return_value=str(real)):
                env, claude = capture_env({"PATH": os.environ["PATH"]}, trial, str(real))
            line = json.dumps({"api_key": "SECRET-1", "text": "hi"}) + "\n"
            done = subprocess.run([claude, "--token", "SECRET-2", '["--token","SECRET-3"]'], input=line,
                                  capture_output=True, text=True, env={**os.environ, **env}, timeout=30)
            self.assertEqual(done.stdout, line + "args 3\n")
            self.assertTrue(env["PATH"].startswith(str(trial / "capture-bin")))
            records = [path.read_text() for path in (trial / "capture").glob("*.json")]
            self.assertEqual(len(records), 1)
            self.assertNotIn("SECRET", records[0])
            record = json.loads(records[0])
            self.assertEqual(record["argv"][1], "<redacted>")
            self.assertIn("PATH", record["env_names"])


if __name__ == "__main__":
    unittest.main(argv=sys.argv[:1])
