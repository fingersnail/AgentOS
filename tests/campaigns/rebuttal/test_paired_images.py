"""Only synthetic build metadata in these negative cases. No worker access."""
from copy import deepcopy
from pathlib import Path
import json
import tempfile
import unittest
from unittest.mock import patch

import freeze
import paired_images as images


class Pairs(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.commit = "a" * 40
        stock, probe = freeze.build_commands(True)
        self.stock = {"model-harness/lib/1": ["native-tools"], "wagent-native-core/lib/2": [], "agent-kernel/bin/3": []}
        observer = dict(self.stock)
        observer.update({"model-harness/lib/1": ["native-observation", "native-tools"],
                         "wagent-native-core/lib/2": ["observation"]})
        self.record = dict(kernel_commit=self.commit, execution="native-tools",
                           stock_command=stock, observation_command=stock + ["--features", images.FEATURE],
                           probe_command=probe, stock_features=self.stock, observation_features=observer,
                           build_identity=dict(commit=self.commit, target=images.TARGET, rustc="cc", cargo="cargo",
                                               lock="d"*64, compiler="a"*64, builder="b"*64, environment="c"*64))
        for role, name in images.FILES.items():
            path = self.root/name
            path.write_bytes(role.encode())
            self.record[role+"_elf_sha256"] = images.digest(path)
            self.record[role+"_multiboot_sha256"] = images.fingerprint(role)
        self.enterContext(patch.object(images, "multiboot", side_effect=lambda p: images.fingerprint(p.read_text())))
        self.record["pair_sha256"] = images.fingerprint(self.record)

    def verify(self, record):
        images.validate(record, self.commit, directory=self.root)

    def test_only_measured_or_scenario_roles(self):
        self.verify(self.record)
        for group, key, role in [("E1", "model", "stock"), ("E3", "scan", "probe"),
                                 ("E6", "native-one", "stock"), ("E5", "eval", "probe")]:
            cell = freeze.cell_identity(self.record, group, key)
            self.assertEqual(cell["elf_sha256"], self.record[role+"_elf_sha256"])

    def test_frozen_command_and_features(self):
        for field, replacement in [
                ("kernel_commit", "b"*40), ("stock_command", self.record["observation_command"]),
                ("observation_command", self.record["stock_command"]),
                ("observation_features", self.stock),
                ("stock_features", self.record["observation_features"]),
                ("observation_features", {**self.record["observation_features"], "foreign": []}),
                ("observation_features", {**self.record["observation_features"], "agent-kernel/bin/3": ["extra"]}),
                ("observation_multiboot_sha256", self.record["stock_multiboot_sha256"])]:
            wrong = deepcopy(self.record)
            wrong[field] = replacement
            del wrong["pair_sha256"]
            wrong["pair_sha256"] = images.fingerprint(wrong)
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.verify(wrong)
        self.record["build_identity"]["lock"] = "1"*64
        with self.assertRaises(ValueError):
            self.verify(self.record)

    def test_campaign_preserves_role(self):
        path = self.root / "kernel-build.json"
        path.write_text(json.dumps(self.record))
        stock, probe, observer = (self.root / images.FILES[r] for r in ("stock", "probe", "observation"))
        measured = freeze.identify(stock, probe, path, native_tools=True)
        self.assertEqual(measured["stock_elf_sha256"], images.digest(stock))
        with self.assertRaises(ValueError):
            freeze.identify(observer, probe, path, native_tools=True)
        path.write_text(json.dumps(dict(self.record, pair_sha256="9"*64)))
        with self.assertRaises(ValueError):
            freeze.identify(stock, probe, path, native_tools=True)

    def test_swapped_missing_and_modified(self):
        path = self.root / images.FILES["observation"]
        for data in (b"stock", b"probe", b"modified", None):
            if data is None:
                path.unlink()
            else:
                path.write_bytes(data)
            with self.assertRaises(ValueError):
                self.verify(self.record)

    def test_read_actual_cargo_layouts(self):
        root = self.root / images.TARGET / "release"
        for part in ("build/model-harness/ab/fingerprint", ".fingerprint/model-harness-ab"):
            d = root / part
            d.mkdir(parents=True)
            p = d / "lib-model_harness.json"
            p.write_text(json.dumps(dict(rustc=1, target=2, path=3, profile=4, rustflags=[], config=5,
                                         features='["native-tools"]')))
            key, = images.features(self.root)
            self.assertTrue(key.startswith("model-harness/"))
            p.unlink()
        with self.assertRaises(ValueError):
            images.features(self.root)
