"""Release source checks in a disposable repository."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


CHECK = Path(__file__).resolve().parents[1] / "scripts" / "check-purity.py"


class PurityTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source = self.root / "kernel/src/lib.rs"
        self.source.parent.mkdir(parents=True)
        self.source.write_text('fn boot() { r.scenario("boot", boot); }\n// D52\n')
        self.git("init", "-q")
        self.git("add", ".")
        self.git("-c", "user.name=Test", "-c", "user.email=test@localhost",
                 "-c", "commit.gpgsign=false", "commit", "-qm", "base")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def scan(self, *args):
        return subprocess.run([sys.executable, CHECK, *args], cwd=self.root,
                              capture_output=True, text=True)

    def test_incremental_and_full(self):
        self.assertEqual(self.scan("--base", "HEAD").returncode, 0)
        self.assertIn("experiment name (D52)", self.scan().stderr)
        self.source.write_text(self.source.read_text() + '// D52\nr.scenario(\n "extra", run);\n')
        rejected = self.scan("--base", "HEAD")
        self.assertNotEqual(rejected.returncode, 0)
        self.assertEqual(rejected.stderr.count("experiment name (D52)"), 1)
        self.assertIn("scenario registration (extra)", rejected.stderr)
        self.assertNotIn("scenario registration (boot)", rejected.stderr)

    def test_release_workspace_dependencies_and_exclusions(self):
        manifest = self.root / "Cargo.toml"
        manifest.write_text('[workspace]\nmembers=["kernel"]\nexclude=["tests/guest-probes"]\n')
        self.assertEqual(self.scan("--base", "HEAD").returncode, 0)
        with manifest.open("a") as stream:
            stream.write('[workspace.dependencies]\nprobe = { path = "tests/guest-probes" }\n')
        self.assertIn("dependency on development sources", self.scan("--base", "HEAD").stderr)
        manifest.write_text('[workspace]\nmembers=["kernel","examples/demo"]\n')
        self.assertIn("dependency on development sources", self.scan("--base", "HEAD").stderr)
        self.source.write_text('const CHANNEL: &str = "Q694";\n')
        self.assertIn("experiment name (Q694)", self.scan("--base", "HEAD").stderr)

    def test_development_dependencies_and_staged_results(self):
        self.source.write_text('include!("../../tests/fixtures/example");\n')
        results = self.root / "tests/results"
        results.mkdir(parents=True)
        (results / "receipt.json").write_text("{}")
        self.git("add", "-f", "tests/results/receipt.json")
        rejected = self.scan("--base", "HEAD")
        self.assertIn("dependency on development sources", rejected.stderr)
        self.assertIn("tracked test output", rejected.stderr)
        self.source.write_text('const PATH: &str = "/opt/d70/bin";\n')
        self.assertIn("evaluation path", self.scan("--base", "HEAD").stderr)


if __name__ == "__main__":
    unittest.main()
