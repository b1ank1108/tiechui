"""Complexity ratchet tests driving scripts/complexity.py with real git and lizard."""
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts/complexity.py"

sys.path.insert(0, str(REPO_ROOT / "scripts"))
import complexity


def rust_fn(name: str, ccn: int, body_prefix: str = "") -> str:
    branches = "".join(f"    if x == {i} {{ return {i}; }}\n" for i in range(ccn - 1))
    return f"pub fn {name}(x: i32) -> i32 {{\n{body_prefix}{branches}    0\n}}\n"


def py_fn(name: str, ccn: int, body_prefix: str = "") -> str:
    branches = "".join(f"    if x == {i}:\n        return {i}\n" for i in range(ccn - 1))
    return f"def {name}(x):\n{body_prefix}{branches}    return 0\n"


def make_executable(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class ComplexityCheck(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git_env = dict(
            os.environ,
            GIT_CONFIG_NOSYSTEM="1",
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_AUTHOR_NAME="Fixture",
            GIT_AUTHOR_EMAIL="fixture@example.invalid",
            GIT_COMMITTER_NAME="Fixture",
            GIT_COMMITTER_EMAIL="fixture@example.invalid",
        )
        subprocess.run(["git", "init", "-q"], cwd=self.repo, env=self.git_env, check=True)

    def write(self, rel: str, content: str) -> Path:
        path = self.repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def write_baseline(self, data: dict) -> Path:
        return self.write(
            "scripts/complexity-baseline.json",
            json.dumps(data, indent=2, sort_keys=True) + "\n",
        )

    def read_baseline(self) -> dict:
        return json.loads((self.repo / "scripts/complexity-baseline.json").read_text(encoding="utf-8"))

    def run_check(self, *args: str, env_overrides=None):
        env = dict(os.environ)
        if env_overrides:
            env.update(env_overrides)
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPT), *args],
            cwd=self.repo,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def stub_bin_with_git(self) -> Path:
        bin_dir = self.root / "stub-bin"
        bin_dir.mkdir(exist_ok=True)
        git_path = shutil.which("git")
        self.assertIsNotNone(git_path)
        link = bin_dir / "git"
        if not link.exists():
            link.symlink_to(git_path)
        return bin_dir

    def test_clean_pass_prints_summary(self):
        self.write("crates/demo/src/lib.rs", rust_fn("ok", 9) + "\n" + rust_fn("legacy", 12))
        self.write_baseline({"crates/demo/src/lib.rs": {"legacy": [12]}})
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        lines = result.stdout.strip().splitlines()
        self.assertEqual(len(lines), 1, result.stdout)
        self.assertIn("1 files", lines[0])
        self.assertIn("1 over-limit", lines[0])
        self.assertIn("12", lines[0])

    def test_new_over_limit_function_fails(self):
        self.write("crates/demo/src/lib.rs", rust_fn("ok", 9) + "\n" + rust_fn("added", 11))
        self.write_baseline({})
        result = self.run_check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("crates/demo/src/lib.rs:13:", result.stderr)
        self.assertIn("added", result.stderr)
        self.assertIn("11", result.stderr)
        self.assertIn("9", result.stderr)
        update = self.run_check("--update")
        self.assertNotEqual(update.returncode, 0)
        self.assertEqual(self.read_baseline(), {})

    def test_worsened_function_fails_even_with_update(self):
        self.write("crates/demo/src/lib.rs", rust_fn("legacy", 14))
        self.write_baseline({"crates/demo/src/lib.rs": {"legacy": [12]}})
        result = self.run_check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("crates/demo/src/lib.rs:1:", result.stderr)
        self.assertIn("legacy", result.stderr)
        self.assertIn("14", result.stderr)
        self.assertIn("12", result.stderr)
        update = self.run_check("--update")
        self.assertNotEqual(update.returncode, 0)
        self.assertEqual(self.read_baseline(), {"crates/demo/src/lib.rs": {"legacy": [12]}})

    def test_stale_baseline_fails_until_updated(self):
        self.write(
            "crates/demo/src/lib.rs",
            rust_fn("improved", 10) + "\n" + rust_fn("fixed", 5),
        )
        self.write_baseline({"crates/demo/src/lib.rs": {"improved": [13], "fixed": [11]}})
        result = self.run_check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("improved", result.stderr)
        self.assertIn("10", result.stderr)
        self.assertIn("13", result.stderr)
        self.assertIn("fixed", result.stderr)
        self.assertIn("11", result.stderr)
        self.assertIn("--update", result.stderr)

        update = self.run_check("--update")
        self.assertEqual(update.returncode, 0, update.stderr + update.stdout)
        self.assertEqual(self.read_baseline(), {"crates/demo/src/lib.rs": {"improved": [10]}})
        clean = self.run_check()
        self.assertEqual(clean.returncode, 0, clean.stderr + clean.stdout)

    def test_rename_fails_with_and_without_update(self):
        self.write("crates/demo/src/lib.rs", rust_fn("renamed", 12))
        self.write_baseline({"crates/demo/src/lib.rs": {"original": [12]}})
        for args in ((), ("--update",)):
            with self.subTest(args=args):
                result = self.run_check(*args)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("renamed", result.stderr)
                self.assertIn("12", result.stderr)
                self.assertIn("9", result.stderr)
        self.assertEqual(self.read_baseline(), {"crates/demo/src/lib.rs": {"original": [12]}})

    def test_move_fails_without_update_and_succeeds_with_update(self):
        self.write("crates/demo/src/dest.rs", rust_fn("moved", 11))
        self.write_baseline({"crates/demo/src/src.rs": {"moved": [12]}})
        without = self.run_check()
        self.assertNotEqual(without.returncode, 0)
        self.assertIn("crates/demo/src/dest.rs:1:", without.stderr)
        self.assertIn("moved", without.stderr)
        self.assertIn("--update", without.stderr)

        with_update = self.run_check("--update")
        self.assertEqual(with_update.returncode, 0, with_update.stderr + with_update.stdout)
        self.assertEqual(self.read_baseline(), {"crates/demo/src/dest.rs": {"moved": [11]}})

        self.write("crates/demo/src/worse.rs", rust_fn("moved", 13))
        (self.repo / "crates/demo/src/dest.rs").unlink()
        worsened_move = self.run_check("--update")
        self.assertNotEqual(worsened_move.returncode, 0)
        self.assertIn("13", worsened_move.stderr)
        self.assertIn("11", worsened_move.stderr)
        self.assertEqual(self.read_baseline(), {"crates/demo/src/dest.rs": {"moved": [11]}})

    def test_update_rejects_worsening_behind_an_improved_namesake(self):
        self.write("crates/demo/src/better.rs", rust_fn("run", 5))
        self.write("crates/demo/src/worse.rs", rust_fn("run", 20))
        baseline = {"crates/demo/src/better.rs": {"run": [21]}}
        self.write_baseline(baseline)
        result = self.run_check("--update")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("crates/demo/src/worse.rs:1: run CCN 20", result.stderr)
        self.assertEqual(self.read_baseline(), baseline)

    def test_duplicate_function_names_in_same_file(self):
        content = rust_fn("dup", 14) + "\n" + rust_fn("dup", 11)
        self.write("crates/demo/src/lib.rs", content)
        self.write_baseline({"crates/demo/src/lib.rs": {"dup": [14, 11]}})
        self.assertEqual(self.run_check().returncode, 0)

        self.write("crates/demo/src/lib.rs", rust_fn("dup", 14) + "\n" + rust_fn("dup", 12))
        worse = self.run_check()
        self.assertNotEqual(worse.returncode, 0)
        self.assertIn("12", worse.stderr)
        self.assertIn("11", worse.stderr)

    def test_silencing_markers_fail_in_rust_and_python(self):
        cases = [
            ("rust_forgives", "crates/demo/src/lib.rs", rust_fn("heavy", 12, "    // #lizard forgives\n")),
            ("rust_forgive", "crates/demo/src/lib.rs", rust_fn("heavy", 12, "    // #lizard forgive\n")),
            ("rust_forgive_global", "crates/demo/src/lib.rs", "// #lizard forgive global\n" + rust_fn("heavy", 12)),
            (
                "rust_forgives_metric",
                "crates/demo/src/lib.rs",
                rust_fn("heavy", 12, "    // #lizard forgives(cyclomatic_complexity)\n"),
            ),
            ("rust_uppercase", "crates/demo/src/lib.rs", rust_fn("heavy", 12, "    // #LIZARD FORGIVES\n")),
            ("rust_generated_upper", "crates/demo/src/lib.rs", "// GENERATED CODE\n" + rust_fn("heavy", 12)),
            ("rust_generated_lower", "crates/demo/src/lib.rs", "// generated code\n" + rust_fn("heavy", 12)),
            ("py_space_forgives", "scripts/tool.py", py_fn("heavy", 12, "    # lizard forgives\n")),
            ("py_compact_forgive", "scripts/tool.py", py_fn("heavy", 12, "    #lizard forgive\n")),
            ("py_forgive_global", "scripts/tool.py", "# lizard forgive global\n" + py_fn("heavy", 12)),
            ("py_generated", "scripts/tool.py", "# GENERATED CODE\n" + py_fn("heavy", 12)),
        ]
        for label, rel, content in cases:
            with self.subTest(case=label):
                for target in ("crates/demo/src/lib.rs", "scripts/tool.py"):
                    path = self.repo / target
                    if path.exists():
                        path.unlink()
                self.write(rel, content)
                self.write_baseline({})
                result = self.run_check()
                self.assertNotEqual(result.returncode, 0, f"{label} should have failed")
                self.assertIn(rel, result.stderr)
                self.assertIn("silencing marker", result.stderr)

    def test_whitelist_file_is_neutralized(self):
        self.write("crates/demo/src/lib.rs", rust_fn("whitelisted", 12))
        self.write("whitelizard.txt", "crates/demo/src/lib.rs:whitelisted\nwhitelisted\n")
        self.write_baseline({})
        result = self.run_check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("whitelisted", result.stderr)

    def test_scope_skips_integration_tests_and_ignored_but_scans_src_tests(self):
        self.write(".gitignore", "crates/demo/src/ignored.rs\n")
        self.write("crates/demo/src/lib.rs", rust_fn("ok", 3))
        subprocess.run(
            ["git", "add", ".gitignore", "crates/demo/src/lib.rs"],
            cwd=self.repo, env=self.git_env, check=True,
        )
        subprocess.run(
            ["git", "commit", "-q", "-m", "init"],
            cwd=self.repo, env=self.git_env, check=True,
        )
        self.write("crates/demo/src/ignored.rs", rust_fn("ignored_heavy", 14))
        self.write("crates/demo/tests/integration.rs", rust_fn("integration_heavy", 14))
        self.write("modules/mod1/tests/integration.rs", rust_fn("mod_integration_heavy", 14))
        self.write("crates/demo/src/tests/unit.rs", rust_fn("unit_heavy", 11))
        self.write_baseline({})
        result = self.run_check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("crates/demo/src/tests/unit.rs", result.stderr)
        self.assertIn("unit_heavy", result.stderr)
        self.assertNotIn("integration_heavy", result.stderr)
        self.assertNotIn("ignored_heavy", result.stderr)

        self.write_baseline({"crates/demo/src/tests/unit.rs": {"unit_heavy": [11]}})
        clean = self.run_check()
        self.assertEqual(clean.returncode, 0, clean.stderr + clean.stdout)
        self.assertIn("2 files", clean.stdout)

    def test_missing_tool_fails_with_install_hint(self):
        self.write("crates/demo/src/lib.rs", rust_fn("ok", 3))
        self.write_baseline({})
        bin_dir = self.stub_bin_with_git()
        result = self.run_check(env_overrides={"PATH": str(bin_dir)})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"lizard=={complexity.LIZARD_VERSION}", result.stderr)

    def test_uvx_offline_fallback_is_used_when_lizard_is_absent(self):
        self.write("crates/demo/src/lib.rs", rust_fn("ok", 3))
        self.write_baseline({})
        bin_dir = self.stub_bin_with_git()
        args_log = self.root / "uvx.args"
        make_executable(
            bin_dir / "uvx",
            f'#!/bin/sh\nprintf "%s\\n" "$*" > "{args_log}"\necho "offline cache miss" >&2\nexit 1\n',
        )
        result = self.run_check(env_overrides={"PATH": str(bin_dir)})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"lizard=={complexity.LIZARD_VERSION}", result.stderr)
        self.assertEqual(
            args_log.read_text(encoding="utf-8").strip(),
            f"--offline lizard@{complexity.LIZARD_VERSION} --version",
        )

    def test_wrong_version_fails_with_install_hint(self):
        self.write("crates/demo/src/lib.rs", rust_fn("ok", 3))
        self.write_baseline({})
        bin_dir = self.stub_bin_with_git()
        make_executable(bin_dir / "lizard", "#!/bin/sh\necho 1.25.0\n")
        result = self.run_check(env_overrides={"PATH": str(bin_dir)})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"expected lizard {complexity.LIZARD_VERSION}, got '1.25.0'", result.stderr)
        self.assertIn(f"lizard=={complexity.LIZARD_VERSION}", result.stderr)

    def test_tool_crash_unparseable_output_and_dropped_file_fail(self):
        self.write("crates/demo/src/lib.rs", rust_fn("ok", 3))
        self.write_baseline({})
        bin_dir = self.stub_bin_with_git()

        make_executable(
            bin_dir / "lizard",
            f'#!/bin/sh\nif [ "$1" = "--version" ]; then echo {complexity.LIZARD_VERSION}; exit 0; fi\necho "boom" >&2\nexit 2\n',
        )
        crashed = self.run_check(env_overrides={"PATH": str(bin_dir)})
        self.assertNotEqual(crashed.returncode, 0)
        self.assertIn("boom", crashed.stderr)
        self.assertIn(f"lizard=={complexity.LIZARD_VERSION}", crashed.stderr)

        make_executable(
            bin_dir / "lizard",
            f'#!/bin/sh\nif [ "$1" = "--version" ]; then echo {complexity.LIZARD_VERSION}; exit 0; fi\necho "not lizard output"\n',
        )
        garbled = self.run_check(env_overrides={"PATH": str(bin_dir)})
        self.assertNotEqual(garbled.returncode, 0)
        self.assertIn("unparseable", garbled.stderr)
        self.assertIn(f"lizard=={complexity.LIZARD_VERSION}", garbled.stderr)

        real = complexity.tool_command()
        self.write("crates/demo/src/dropped.rs", rust_fn("heavy", 12))
        make_executable(
            bin_dir / "lizard",
            f'#!/bin/sh\nif [ "$1" = "--version" ]; then echo {complexity.LIZARD_VERSION}; exit 0; fi\n'
            f'exec {" ".join(real)} crates/demo/src/lib.rs\n',
        )
        dropped = self.run_check(env_overrides={"PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}"})
        self.assertNotEqual(dropped.returncode, 0)
        self.assertIn("analyzed 1 files, expected 2", dropped.stderr)

    def test_recipe_leaves_the_following_recipes_to_just(self):
        dry_run = subprocess.run(
            ["just", "--dry-run", "complexity", "packaging-check"],
            cwd=REPO_ROOT, capture_output=True, text=True, check=True,
        )
        self.assertEqual(
            [line.split()[2] for line in dry_run.stderr.splitlines()], ["scripts/complexity.py", "-m"],
        )

    def test_ci_workflow_pins_same_lizard_version_before_offline_checks(self):
        ci_text = (REPO_ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        versions = re.findall(r"lizard==([0-9]+\.[0-9]+\.[0-9]+)", ci_text)
        self.assertEqual(versions, [complexity.LIZARD_VERSION])
        setup_python = ci_text.index("actions/setup-python")
        install_lizard = ci_text.index(f"lizard=={complexity.LIZARD_VERSION}")
        offline_checks = ci_text.index("Prepare offline checks")
        self.assertLess(setup_python, install_lizard)
        self.assertLess(install_lizard, offline_checks)


if __name__ == "__main__":
    unittest.main()
