import json
import os
from contextlib import nullcontext
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import campaign
import freeze
import worker_scratch
from freeze import digest, image_role
from q1.quality_campaign import QualityBudget
from q1 import stage_terminal
from q1.stage_terminal import qualified_tasks
from schedule import distinct_jobs, required_inputs, schedule


class SelectionTest(unittest.TestCase):
    def test_freeze_replaces_inherited_target_and_publishes_both_images(self):
        destination = self.root / "published"
        build_dirs = []

        def stock(command, *, check, env):
            target = Path(env["CARGO_TARGET_DIR"])
            build_dirs.append(target.parent)
            self.assertEqual(target.parent.parent, worker_scratch.parent())
            self.assertEqual(Path(env["TMPDIR"]), target.parent / "tmp")
            binary = target / "x86_64-unknown-none/release/agent-kernel"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"stock")

        def output(command, **kwargs):
            if command[0] == "git":
                return "" if command[1] == "status" else "a" * 40
            probe = Path(kwargs["env"]["CARGO_TARGET_DIR"]) / "agent-probe-kernel"
            self.assertEqual(probe.parent.parent, build_dirs[0])
            probe.write_bytes(b"probe")
            return str(probe)

        with (patch.object(freeze.socket, "gethostname", return_value="gpusrv62"),
              patch.object(worker_scratch, "on_worker", return_value=True),
              patch.object(worker_scratch, "RESULTS", self.root.resolve()),
              patch.dict(os.environ, CARGO_TARGET_DIR="/tmp/old-target"),
              patch.object(freeze.subprocess, "check_output", output),
              patch.object(freeze.subprocess, "run", stock)):
            freeze.freeze(destination)
        self.assertFalse(build_dirs[0].exists())
        self.assertEqual((destination / "agent-kernel").read_bytes(), b"stock")
        self.assertEqual((destination / "agent-probe-kernel").read_bytes(), b"probe")
        freeze.verify(json.loads((destination / "kernel-build.json").read_text()))

    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        stock, probe = self.root / "stock", self.root / "probe"
        stock.write_bytes(b"release fixture")
        probe.write_bytes(b"probe fixture")
        (self.root / "kernel-build.json").write_text(json.dumps(dict(
            kernel_commit="f" * 40, stock_elf_sha256=digest(stock), probe_elf_sha256=digest(probe))))
        self.common = ["--run-id", "targeted", "--kernel", str(stock), "--probe-kernel", str(probe)]

    def args(self, *extra):
        return campaign.parse_args(self.common + list(extra))

    def test_e1_task_budget_reaches_both_collectors_and_preserves_checker_limit(self):
        (self.root / "blobs").mkdir()
        (self.root / "blobs/script").write_text("{}")
        limit = 7200
        for task_limit in (None, 900):
            with self.subTest(task_limit=task_limit):
                out = self.root / f"pair-{task_limit}"
                pack = {"script": "script"}
                if task_limit is not None:
                    pack["replay_budget"] = {"total_s": task_limit, "foreground_wait_s": 850}
                args = stage_terminal.arguments([
                    "--bundle", str(self.root), "--sha256", "abc", "--kernel", str(self.root / "stock"),
                    "--width", "1", "--mode", "A", "--pair", "1", "--delay", "none", "--smoke",
                    "--e1-clocks", "--arm-timeout", str(limit), "--rebuttal-slot", "0", "--out", str(out),
                    "--linux-configuration", "codex", "on", "default"])

                def launch(command, **kwargs):
                    if "--collect-only" not in command:
                        return 23
                    folder = Path(command[command.index("--out") + 1])
                    folder.mkdir()
                    name = "capture.json" if folder.name == "gateway" else "series.json"
                    (folder / name).write_text("{}")
                    if folder.name == "linux":
                        guest = folder / "round-1/guest"
                        guest.mkdir(parents=True)
                        trial = command[command.index("--trial-timeout") + 1]
                        cell = {"name": "codex", "command": ["vm", "--timeout", "7200", "--trial-timeout", trial]}
                        (guest / "environment.json").write_text(json.dumps({"cells": [cell]}))
                    return 0

                with patch.object(stage_terminal, "validate", return_value=pack), \
                     patch.object(stage_terminal, "snapshot", return_value={}), \
                     patch("campaigns.rebuttal.slots.owns_capture", return_value=True), \
                     patch("campaigns.rebuttal.slots.pinned", return_value=nullcontext()), \
                     patch("campaigns.rebuttal.slots.grade_fds", return_value=()), \
                     patch.dict(os.environ, REBUTTAL_CHECKER_IMAGE="fixture"), \
                     patch.object(stage_terminal.subprocess, "call", side_effect=launch):
                    self.assertEqual(stage_terminal.run_pair(args), 1)
                    # Reopen the sealed pair in the same order. One checker reaches
                    # its own VM cap before the enclosing cell watchdog fires.
                    args.phase = "grade"
                    with patch.object(stage_terminal.subprocess, "call", side_effect=[23, 124]):
                        self.assertEqual(stage_terminal.run_pair(args), 124)
                steps = json.loads((out / "steps.json").read_bytes())
                self.assertEqual([s["rc"] for s in steps], [0, 0, 23, 23, 23, 124])
                for step in steps:
                    checking = step["phase"] == "grade-only"
                    flag = "--timeout" if checking or step["side"] == "gateway" else "--trial-timeout"
                    cmd = step["command"]
                    self.assertEqual(int(cmd[cmd.index(flag) + 1]), limit if checking else task_limit or limit)
                receipt = json.loads((out / "time-limits.json").read_bytes())
                self.assertEqual(receipt["gateway"]["batch_s"], task_limit or limit)
                self.assertEqual(receipt["linux"][0]["session_s"], task_limit or limit)
                self.assertEqual(receipt["checker_timeout_s"], limit)

    def test_plan_registers_only_the_requested_cell(self):
        with patch.object(campaign, "RESULTS", self.root), \
             patch("campaign.socket.gethostname", return_value="gpusrv62"), \
             patch("campaign.os.sched_setaffinity"), \
             patch("campaign.source_revision", return_value="a" * 40):
            args = self.args("--plan", "--experiment", "E4", "--cell", "subscription-order")
            self.assertEqual(campaign.main(args), 0)
        reg = json.loads((self.root / "targeted/registration.json").read_bytes())
        self.assertEqual(reg["selected_cell"], "E4/subscription-order")
        self.assertEqual(reg["image_roles"], {"E4/subscription-order": "probe"})
        self.assertIsNone(reg["inventory_sha256"])
        (experiment, key, arms), = reg["jobs"]
        self.assertEqual((experiment, key), ("E4", "subscription-order"))
        self.assertIn("--require-complete", arms[0][1])
        home = campaign.prepare_home(self.root, None)
        self.assertTrue((home / ".cache").is_dir())
        self.assertFalse((home / ".cache/agent-os/terminal-bench").exists())

    def test_nonterminal_plans_skip_bundle_loading(self):
        for experiment, cell in (("E0", "recovery"), ("E5", "wake-1000-1"), ("E6", "index")):
            with self.subTest(experiment=experiment):
                args = self.args("--experiment", experiment, "--cell", cell)
                self.assertEqual(required_inputs(args), set())
                self.assertEqual([(e, k) for e, k, _ in schedule(args)], [(experiment, cell)])
        self.assertEqual({e for e, _, _ in schedule(self.args("--experiment", "E4", "--experiment", "E5"))},
                         {"E4", "E5"})

    def test_graph_pair_uses_the_registered_slot_and_trace_source(self):
        from d68.run import TIMING
        from slots import timing_cpus

        for slot in ("0", "1"):
            args = self.args("--experiment", "E4", "--cell", "idle-and-crowded",
                             "--slot", slot, "--publication", str(self.root))
            (_, _, [(_, command)]), = schedule(args)
            group = command[command.index("--cpu-group") + 1]
            self.assertEqual(TIMING[group], list(timing_cpus(slot)))
            self.assertEqual(Path(command[command.index("--publication") + 1]), self.root)

    def test_graph_boot_files_follow_the_serialized_workload(self):
        from d68 import guest

        plan, worker = self.root / "input.json", self.root / "reference"
        for engine in ("stream", "linux", "unknown"):
            plan.write_text(json.dumps({"engine": engine}))
            with self.subTest(engine=engine), patch.object(guest, "snapshot", side_effect=InterruptedError):
                with self.assertRaises(ValueError if engine == "unknown" else InterruptedError):
                    guest.run(self.root, plan, self.root / "probe", worker, 8, True, 60, None)
                if engine != "unknown":
                    cmd = json.loads((self.root / "command.json").read_bytes())
                    files = [cmd[i+1] for i, flag in enumerate(cmd) if flag == "--file"]
                    self.assertEqual(files, [f"d68.json={plan}"] + ([f"d68-sum={worker}"] if engine == "linux" else []))

    def test_native_graph_requires_both_worker_receipts_and_isolated_inputs(self):
        argv = ["--loads", "1", "--pairs", "1", "--kernel", "probe"]
        cell = dict(elf_sha256="elf", kernel_commit="revision")
        pair = self.root / "stream-1x-p1"
        pair.mkdir()
        plan = pair / "input.json"
        plan.write_text('{"engine":"stream"}')
        item = dict(directory=pair.name, input_sha256=digest(plan), engine="stream", order=["off", "on"])
        reg = dict(kernel_sha256="elf", source_revision="revision", schedule=[item])
        manifest = self.root / "registration.json"
        manifest.write_text(json.dumps(reg))
        command = ["--kernel", "probe", "--accel", "kvm", "--file", f"d68.json={plan.resolve()}"]
        for arm in item["order"]:
            (pair / arm).mkdir()
            (pair / arm / "command.json").write_text(json.dumps(command))
            (pair / arm / "guest.json").write_text('{"engine":"stream"}')
        campaign.verify_stream_pairs(self.root, argv, cell)
        for path, value in [(manifest, dict(reg, kernel_sha256="other")), (manifest, dict(reg, schedule=[])),
                            (manifest, dict(reg, schedule=[item, item])), (plan, {}),
                            (pair / "on/command.json", command + ["--file", "d68-sum=reference"]),
                            (pair / "off/command.json", command + ["--tool-volume", "image"]),
                            (pair / "on/command.json", command + ["--kernel", "wrong"]),
                            (pair / "off/command.json", command + ["--accel", "tcg"]),
                            (pair / "off/guest.json", {"engine": "linux"})]:
            original = path.read_bytes()
            path.write_text(json.dumps(value))
            with self.subTest(path=path, value=value), self.assertRaises(ValueError):
                campaign.verify_stream_pairs(self.root, argv, cell)
            path.write_bytes(original)

    def test_overlapping_timing_layouts_exclude_only_shared_cpus(self):
        import time
        from joint import timing_locks

        with patch.object(timing_locks, "HOST_LOCK_DIR", self.root):
            with timing_locks.reserve_group("8-15", cpus=range(8, 16)):
                for group in ("10-17", "12-13"):
                    with self.assertRaises(timing_locks.TimingWindowExpired):
                        with timing_locks.reserve_group(group, latest_start=time.time()+.03):
                            self.fail("overlapping reservations both acquired")
                for group in ("0-7", "16-17"):
                    with timing_locks.reserve_group(group, latest_start=time.time()+.5):
                        pass
            with timing_locks.reserve_group("10-17", latest_start=time.time()+.5):
                pass

    def test_required_assets_follow_selected_work(self):
        terminal = {"checker_image", "inventory", "cache"}
        full = terminal | {"publication", "toolbox", "model_config"}
        for options, expected in (
            ([], full), (["--smoke"], terminal | {"toolbox"}),
            (["--experiment", "E0", "--cell", "waiting"], {"checker_image"}),
            (["--experiment", "E3"], {"checker_image", "publication"}),
            (["--experiment", "E1"], terminal), (["--experiment", "E2"], terminal | {"toolbox", "model_config"}),
            (["--experiment", "E6"], terminal | {"publication"}),
            (["--experiment", "E6", "--cell", "context"], {"publication"}),
            (["--experiment", "E6", "--cell", "model-io-example-128-1"], terminal),
        ):
            with self.subTest(options=options):
                self.assertEqual(required_inputs(self.args(*options)), expected)
        with patch("schedule.registered_points", return_value=([], [])):
            with self.assertRaisesRegex(ValueError, "expected 37 qualified tasks"):
                list(schedule(self.args("--experiment", "E6")))

    def test_model_cells_use_the_timeout_from_the_qualified_bundle(self):
        args = self.args("--experiment", "E6", "--smoke", "--checker-image", "checker", "--timeout", "600")
        (self.root / "bundle.json").write_text(json.dumps({"replay_budget": {"total_s": 120}}))
        point = ("hello-world", "reference_solution", "A", self.root, "abc", None)
        cells = {key: arms for _, key, arms in schedule(args, [point])}
        arms = cells["model-io-hello-world-1-1"]
        self.assertEqual({side for side, _ in arms}, {"on", "off"})
        for _, command in arms:
            wrapper, replay = command[:command.index("--")], command[command.index("--") + 1:]
            self.assertEqual(wrapper[wrapper.index("--checker-timeout") + 1], "600")
            self.assertEqual(replay[replay.index("--timeout") + 1], "120")

    def test_linux_peer_selection_keeps_its_guest_and_cli_limits(self):
        for key, side in (("waiting-round", "waiting"), ("recovery-guest", "recovery")):
            with self.subTest(key=key):
                args = self.args("--experiment", "E0", "--cell", key, "--checker-image", "checker",
                                 "--timeout", "80", "--waiting-cli-timeout", "7")
                self.assertEqual(required_inputs(args), {"checker_image"})
                (experiment, cell, arms), = schedule(args)
                (arm, command), = arms
                self.assertEqual((experiment, cell, arm), ("E0", key, "linux"))
                self.assertEqual(command[command.index("--side") + 1], side)
                self.assertEqual(command[command.index("--timeout") + 1], "7" if side == "waiting" else "80")

    def test_trace_registrations_preserve_workload_and_arm_order(self):
        args = self.args("--experiment", "E3", "--publication", str(self.root), "--checker-image", str(self.root))
        cells = {key: arms for _, key, arms in schedule(args, [])}
        self.assertEqual(len(cells), 30)
        self.assertIn("1000-codex", cells)
        self.assertNotIn("n1000-x1-codex-1", cells)
        self.assertEqual([s for s,_ in cells["n1000-x1-claude-1"]], ["claude","guest"])
        arms = dict(cells["n1000-x16-codex-2"])
        self.assertIn("{trace-plan}", arms["codex"])
        guest = arms["guest"]
        self.assertEqual([str(guest[guest.index(f)+1]) for f in ("--size","--arrival-scale","--seed","--kernel")],
                         ["1000","16","18",str(self.root/"probe")])

    def test_environment_alias_requires_identical_order_and_arguments(self):
        args = self.args("--experiment","E5","--experiment","E6","--publication",str(self.root))
        jobs, aliases = distinct_jobs(list(schedule(args, [])))
        self.assertEqual(aliases, {f"E6/environment-{n}": f"E5/missing-{n}" for n in range(1,5)})
        self.assertFalse(any(k.startswith("environment-") for _,k,_ in jobs))
        left = [("guest",["--seed","17"]),("linux-restart",["--seed","17"])]
        independent, aliases = distinct_jobs([("E5","missing-1",left),("E6","environment-1",left[::-1])])
        self.assertEqual((len(independent), aliases), (2,{}))
        selected = self.args("--experiment","E6","--cell","native-example-1")
        self.assertEqual(required_inputs(selected), {"inventory","cache","checker_image"})
        self.assertEqual(image_role("E6","native-example-1"), "stock")

    def test_typo_or_ambiguous_selection_rejected(self):
        for options, message in ((["--cell", "index"], "one --experiment"),
                                 (["--experiment", "E4", "--experiment", "E5", "--cell", "index"], "one --experiment"),
                                 (["--experiment", "E4", "--cell", "missing"], "no registered cell")):
            with self.subTest(options=options), self.assertRaisesRegex(ValueError, message):
                list(schedule(self.args(*options)))

    def test_one_quality_cell_preserves_the_frozen_ledger_task_set(self):
        tasks = sorted(qualified_tasks())
        cohort = dict(tasks=[dict(task=t) for t in tasks], max_calls_per_trial=4,
                      call_limits=dict(total=100, recording=60, quality=40))
        for module in ("q1.quality_campaign", "q1.record_budget"):
            lookup = patch(module + ".task_cohort", return_value=cohort)
            lookup.start()
            self.addCleanup(lookup.stop)
        selected = tasks[7]
        points = [(selected, "recorded", "A", self.root / selected, "abc", None)]
        inventory = self.root / "inventory.json"
        inventory.write_text("[]")
        args = self.args("--experiment", "E2", "--cell", selected, "--inventory", str(inventory),
                         "--checker-image", "checker", "--cache", "cache", "--toolbox", "tools",
                         "--model-config", "config")
        with patch.object(campaign, "RESULTS", self.root), \
             patch("campaign.socket.gethostname", return_value="gpusrv62"), \
             patch("campaign.os.sched_setaffinity"), \
             patch("campaign.source_revision", return_value="a" * 40), \
             patch("campaign.image_identity", return_value="b" * 64), \
             patch("schedule.registered_points", return_value=(points, [])), \
             patch("campaign.grading_queue", side_effect=RuntimeError("grading unavailable")):
            with self.assertRaisesRegex(RuntimeError, "grading unavailable"):
                campaign.main(args)
        for task in tasks:
            QualityBudget(args.budget_ledger, task, "linux", args.deployment)
        with self.assertRaisesRegex(ValueError, "outside the frozen E2 deployment"):
            QualityBudget(args.budget_ledger, "unregistered-task", "linux", args.deployment)
        reg = json.loads((self.root / "targeted/registration.json").read_bytes())
        (experiment, key, arms), = reg["jobs"]
        self.assertEqual((experiment, key), ("E2", selected))
        self.assertEqual([side for side, _ in arms], ["gateway", "linux"])
