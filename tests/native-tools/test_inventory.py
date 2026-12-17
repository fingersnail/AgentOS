"""Generated recursive cases for the offline scanner. No recording or execution."""
import unittest

from inventory import Scan


class StaticScan(unittest.TestCase):
    def test_pipeline_and_children(self):
        scan = Scan(None, {"initial": {}})
        scan.shell("""cat > runner.py <<'END'
import subprocess as proc
proc.run(['bash','-c','head -c 2 | tr a b'])
proc.check_call(dynamic)
END
python3 runner.py | cat
printf '%s' "$(wc -l < input)"
find . -name '*.md' -exec grep -n token {} \\;
""")
        tools = {d["tool"] for d in scan.calls}
        self.assertTrue({"python3", "bash", "head", "tr", "wc", "grep", "shell:pipeline",
                         "shell:command_substitution", "unresolved"} <= tools)
        self.assertIn(["python-subprocess"], [d["family"] for d in scan.calls])
        self.assertTrue(any("python:run" in d["via"] and d["tool"] == "tr" for d in scan.calls))

    def test_generated_make(self):
        scan = Scan(None, {"initial": {}})
        scan.shell("""cat > Makefile <<'END'
FC = placeholder
all:
\t$(FC) -c unit.f90
END
sed -i 's/^FC = placeholder/FC = gfortran/' Makefile
make
""")
        self.assertTrue(any(d["tool"] == "gfortran" and "recipe" in d["via"] for d in scan.calls))
        self.assertFalse(any(d["tool"] == "placeholder" for d in scan.calls))

    def test_cycles_and_unknowns(self):
        scan = Scan(None, {"initial": {}})
        scan.files["/app/cycle.sh"] = "source cycle.sh"
        scan.shell('source cycle.sh\n"$cmd" arg\nvim -c "execute dynamic"\n')
        gaps = {d["family"][0] for d in scan.calls if d["status"] == "unknown"}
        self.assertTrue({"cycle-or-depth", "dynamic-command", "vim-expression"} <= gaps)


if __name__ == "__main__":
    unittest.main()
