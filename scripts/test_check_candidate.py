"""Offline fixtures for check-candidate.py. Only the temporary repository is staged."""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

CHECK = Path(__file__).resolve().with_name("check-candidate.py")
PACKAGE = '[package]\nname = "{}"\nversion = "0.1.0"\nedition = "2024"\n'
ROOT = PACKAGE.format("app") + """
[workspace]
members = ["inner", "leaf"]
[workspace.dependencies]
shared = { package = "leaf", path = "leaf" }
[dependencies]
inner = { path = "inner" }
"""
INNER = PACKAGE.format("inner") + "[dependencies]\nshared.workspace = true\n"


class CandidateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.cmd("git", "init", "-q")
        for directory, text in [(".", ROOT), ("inner", INNER), ("leaf", PACKAGE.format("leaf"))]:
            path = self.repo / directory
            (path / "src").mkdir(parents=True)
            (path / "src/lib.rs").touch()
            (path / "Cargo.toml").write_text(text)
        self.cmd("cargo", "generate-lockfile", "--offline")
        self.lock = self.repo / "Cargo.lock"

    def cmd(self, *args):
        return subprocess.check_output(args, cwd=self.repo, env=self.env, text=True).strip()

    def tree(self):
        self.cmd("git", "add", "-fA", "--", ".")
        return self.cmd("git", "write-tree")

    def check(self, tree, *, ok=False, message=""):
        result = subprocess.run([sys.executable, CHECK, tree], cwd=self.repo, env=self.env,
                                capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        self.assertIn(tree, result.stdout)
        self.assertIn(message, result.stderr)

    def test_uses_only_candidate_blobs(self):
        # A normal archive omits this required file. Later the index, Cargo
        # config and checkout all differ from the selected good tree.
        (self.repo / ".gitattributes").write_text("leaf/src/lib.rs export-ignore\n")
        good = self.tree()
        (self.repo / "Cargo.toml").write_text(ROOT.replace("shared =", "removed ="))
        bad = self.tree()
        (self.repo / "Cargo.toml").write_text(ROOT)
        self.check(bad, message="shared")
        self.lock.write_text("broken")
        (self.repo / ".cargo").mkdir()
        (self.repo / ".cargo/config.toml").write_text("invalid TOML!")
        index = self.repo / ".git/index"
        before = index.read_bytes()
        self.check(good, ok=True)
        self.assertEqual(index.read_bytes(), before)
        self.assertEqual(self.lock.read_text(), "broken")

    def test_checkout_cannot_supply_config_or_links(self):
        source = self.repo / "leaf/src/lib.rs"
        source.unlink()
        source.symlink_to("../../src/lib.rs")
        good = self.tree()
        self.check(good, ok=True)
        source.unlink()
        source.symlink_to(self.repo / "src/lib.rs")
        self.check(self.tree(), message="outside candidate")
        self.env["TMPDIR"] = str(self.repo)
        self.check(good, message="TMPDIR")

    def test_missing_source_cannot_be_supplied_by_checkout(self):
        source = self.repo / "leaf/src/lib.rs"
        source.unlink()
        tree = self.tree()
        source.touch()
        self.check(tree, message="leaf")

    def test_missing_and_wrong_lock(self):
        original = self.lock.read_text()
        self.lock.unlink()
        missing = self.tree()
        self.lock.write_text(original)
        self.check(missing, message="Cargo.lock")
        self.lock.write_text(original.replace('version = "0.1.0"', 'version = "0.2.0"', 1))
        self.check(self.tree(), message="Cargo.lock")

    def test_root_and_internal_changes(self):
        # All packages remain members throughout. A package list alone cannot
        # detect a removed edge, including one for a non-host target.
        root = self.repo / "Cargo.toml"
        inner = self.repo / "inner/Cargo.toml"
        for manifest in [ROOT.replace("0.1.0", "0.2.0"), ROOT.split("[dependencies]")[0]]:
            root.write_text(manifest)
            self.check(self.tree(), message="Cargo.lock")
        root.write_text(ROOT)
        inner.write_text(PACKAGE.format("inner"))
        self.check(self.tree(), message="Cargo.lock")
        self.cmd("cargo", "generate-lockfile", "--offline")
        self.check(self.tree(), ok=True)
        target = """[target.'cfg(target_os = "none")'.dependencies]"""
        inner.write_text(INNER.replace("[dependencies]", target))
        self.check(self.tree(), message="Cargo.lock")
        self.cmd("cargo", "generate-lockfile", "--offline")
        self.check(self.tree(), ok=True)

    def test_spurious_lock_entries(self):
        original = self.lock.read_text()
        self.lock.write_text(original + '\n[[package]]\nname = "ghost"\nversion = "1.0.0"\n')
        self.check(self.tree(), message="ghost")
        self.lock.write_text(original.replace(' "leaf",', ' "leaf", "ghost",'))
        self.check(self.tree(), message="ghost")


if __name__ == "__main__":
    unittest.main()
