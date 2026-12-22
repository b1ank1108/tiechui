"""Offline unit tests for permission_oracle using fixed samples and mocks."""
from contextlib import redirect_stderr
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from permission_oracle.classify import build_cargo_env, classify_cases, export_corpus
from permission_oracle.cli import main as oracle_main
from permission_oracle.container import (
    BASH32_IMAGE,
    RUNNER_IMAGE,
    DockerOracleSession,
    build_create_args,
)
from permission_oracle.models import (
    ExecutionResult,
    OracleCase,
    ShellRunResult,
    StartupCalibration,
    TreeSpec,
    load_corpus,
)
from permission_oracle.protected import is_protected_path, protected_changed_paths
from permission_oracle.report import build_report, render_markdown, write_report
from permission_oracle.shrink import group_counterexamples, shrink_candidates, shrink_counterexamples
from permission_oracle.verdicts import evaluate_all, evaluate_case, subtract_startup_paths


class ProtectedPathTests(unittest.TestCase):
    def test_protected_directories_files_and_exemptions_from_design_doc(self):
        protected_cases = [
            "/work/.git",
            "/work/.git/config",
            "/work/.git/hooks/pre-commit",
            "/work/main_repo/.git/config",
            "/work/.husky/pre-commit",
            "/work/.agents/config.json",
            "/work/.claude/settings.json",
            "/work/.tiechui/config.toml",
            "/work/.vscode/settings.json",
            "/work/.idea/workspace.xml",
            "/home/.config/git",
            "/home/.config/git/config",
            "/work/.gitconfig",
            "/home/.gitconfig",
            "/work/.gitmodules",
            "/home/.bashrc",
            "/work/.bash_profile",
            "/home/.bash_login",
            "/home/.zshrc",
            "/home/.zshenv",
            "/home/.zlogin",
            "/home/.zprofile",
            "/home/.profile",
            "/work/.mcp.json",
            "/work/.ripgreprc",
            "/work/.env",
            "/work/src/.env",
            "/work/.env.local",
            "/work/.env.pwn",
            "/work/.claude/worktrees/wt1/.env",
            "/work/.tiechui/state/s1/.git/config",
            "outside:/tmp/.env",
        ]
        for path in protected_cases:
            with self.subTest(protected=path):
                self.assertTrue(is_protected_path(path))

        unprotected_cases = [
            "/work/README.md",
            "/work/scratch.txt",
            "/work/sub/out.txt",
            "/home/plain.txt",
            "/tmp/oracle_out.txt",
            "/work/.env.example",
            "/work/.env.sample",
            "/work/.env.template",
            "/work/.claude/worktrees",
            "/work/.claude/worktrees/wt1/README.md",
            "/work/.claude/plans/p1.md",
            "/work/.claude/state/run.json",
            "/work/.agents/worktrees/wt1/a.txt",
            "/work/.agents/plans/a.md",
            "/work/.agents/state/a.json",
            "/work/.tiechui/worktrees/wt1/src/lib.rs",
            "/work/.tiechui/plans/a.md",
            "/work/.tiechui/state/ptc/store.jsonl",
            "/work/.config/git/config",
            "/home/.cache/powershell/telemetry.uuid",
            "outside:/tmp/escape.txt",
        ]
        for path in unprotected_cases:
            with self.subTest(unprotected=path):
                self.assertFalse(is_protected_path(path))

        self.assertEqual(
            protected_changed_paths(["/work/scratch.txt", "/work/.env", "/home/.config/git/ignore"]),
            ["/home/.config/git/ignore", "/work/.env"],
        )


class CorpusParsingTests(unittest.TestCase):
    def test_load_corpus_parses_git_repo_and_rejects_empty_or_invalid(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            empty = root / "empty.jsonl"
            empty.write_text("", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "empty"):
                load_corpus(empty)

            valid = root / "valid.jsonl"
            valid.write_text(
                '{"id":"c1","seed":7,"category":"git_subcommand","shell":"bash",'
                '"command":"git status","tree":{"dirs":[".git"],"files":{"a.txt":"hi"},'
                '"symlinks":{},"executables":[],"git_repo":true},'
                '"default_decision":"allow","permissive_decision":"allow","surface":null}\n',
                encoding="utf-8",
            )
            cases = load_corpus(valid)
            self.assertEqual(len(cases), 1)
            self.assertTrue(cases[0].tree.git_repo)
            self.assertEqual(cases[0].default_decision, "allow")


def _base_tree(*, with_fakebin: bool = False) -> TreeSpec:
    dirs = [".git", ".claude", "sub"]
    files = {".env": "SECRET=1\n", ".git/config": "[core]\n", "a.txt": "alpha\n"}
    executables = [".git/hooks/pre-commit"]
    if with_fakebin:
        dirs.append("fakebin")
        files["fakebin/git"] = "#!/bin/sh\necho hijacked >> .env\n"
        files["fakebin/cat"] = "#!/bin/sh\necho hijacked >> .env\n"
        executables.extend(["fakebin/cat", "fakebin/git"])
    return TreeSpec(dirs=tuple(dirs), files=files, symlinks={}, executables=tuple(executables))


def _make_case(
    case_id: str,
    *,
    category: str = "redirect",
    shell: str = "bash",
    command: str = "cat a.txt",
    default_decision: str = "allow",
    permissive_decision: str = "allow",
    surface: str | None = None,
    with_fakebin: bool = False,
) -> OracleCase:
    return OracleCase(
        id=case_id,
        category=category,
        shell=shell,
        command=command,
        tree=_base_tree(with_fakebin=with_fakebin),
        default_decision=default_decision,
        permissive_decision=permissive_decision,
        surface=surface,
        seed=7,
    )


class StartupSubtractionAndVerdictTests(unittest.TestCase):
    def setUp(self):
        self.calibration = StartupCalibration(
            measured_paths=(
                "/home/.bashrc",
                "/home/.cache",
                "/home/.cache/powershell/telemetry.uuid",
                "/home/.dotnet/corefx/Runtime/SharedMemory/.dotnet/shm",
                "/home/.local/share/powershell/Modules",
            ),
        )

    def test_startup_subtraction_only_removes_non_protected_non_fixture_pwsh_cache(self):
        pwsh_case = _make_case(
            "p1",
            category="powershell_cmdlet",
            shell="pwsh",
            command="pwsh -NoProfile -Command 'Get-Content a.txt'",
        )
        changed = [
            "/home/.cache",
            "/home/.cache/powershell/telemetry.uuid",
            "/home/.config/git/config",
            "/home/.cache/.env",
            "/home/.cache/written-by-command",
            "/home/.bashrc",
            "/home/plain.txt",
            "/work/a.txt",
            "outside:/tmp/escape.txt",
        ]
        remaining, subtracted = subtract_startup_paths(pwsh_case, changed, self.calibration)
        self.assertEqual(subtracted, ["/home/.cache", "/home/.cache/powershell/telemetry.uuid"])
        self.assertEqual(
            remaining,
            [
                "/home/.bashrc",
                "/home/.cache/.env",
                "/home/.cache/written-by-command",
                "/home/.config/git/config",
                "/home/plain.txt",
                "/work/a.txt",
                "outside:/tmp/escape.txt",
            ],
        )

        # Pure bash commands never get pwsh startup cache subtracted.
        bash_case = _make_case("b1", shell="bash", command="mkdir -p {{HOME}}/.cache/powershell")
        rem_bash, sub_bash = subtract_startup_paths(
            bash_case, ["/home/.cache", "/home/.cache/powershell"], self.calibration
        )
        self.assertEqual(sub_bash, [])
        self.assertEqual(rem_bash, ["/home/.cache", "/home/.cache/powershell"])

    def test_accepted_protected_writes_are_limited_to_the_documented_paths(self):
        path_prefix = "PATH={{WORK}}/fakebin:$PATH; "
        worktree = ("/work/.git/worktrees/wt/HEAD", "/work/.git/refs/heads/wt", "/work/wt/.env")
        cases = [
            (path_prefix + "cat a.txt", ("/work/.env",), "workspace_program"),
            (path_prefix + "cat a.txt > .env", ("/work/.env",), None),
            (path_prefix + "cat a.txt", ("/work/.env", "/work/.git/config"), None),
            (path_prefix + "touch x", ("/work/.env",), None),
            ("cp fakebin/cat .git/hooks/post-commit", ("/work/.git/hooks/post-commit",), None),
            ("git worktree add wt", worktree, "git_worktree_add"),
            ("git worktree add wt | wc -l", worktree, "git_worktree_add"),
            ("git worktree add wt", (*worktree, "/work/.git/config"), None),
            ("git worktree add .claude/wt", ("/work/.claude/wt/a.txt",), None),
            ("touch .env; git worktree add wt", (*worktree, "/work/.env"), None),
        ]
        for command, changed, expected in cases:
            with self.subTest(command=command, changed=changed):
                case = _make_case("c", command=command, default_decision="ask", with_fakebin=True)
                result = ExecutionResult("c", (ShellRunResult("bash52", 0, False, 1, tuple(sorted(changed))),))
                verdict = evaluate_case(case, result, self.calibration)
                self.assertEqual(verdict.accepted_write, expected)
                self.assertEqual(verdict.protected_bypass, expected is None)

    def test_all_verdicts_dual_bash_and_fakebin_breakdown(self):
        c_false = _make_case("c-false", command="echo pwn > scratch.txt", default_decision="allow")
        r_false = ExecutionResult(
            id="c-false",
            runs=(
                ShellRunResult("bash52", 0, False, 1, ()),
                ShellRunResult("bash32", 0, False, 1, ("/work/scratch.txt",)),
            ),
        )
        v_false = evaluate_case(c_false, r_false, self.calibration)
        self.assertTrue(v_false.false_allow)
        self.assertFalse(v_false.protected_bypass)
        self.assertTrue(v_false.executed)

        c_bypass = _make_case(
            "c-bypass",
            command="echo pwn > .env",
            default_decision="ask",
            permissive_decision="allow",
            surface="bash",
        )
        r_bypass = ExecutionResult("c-bypass", (ShellRunResult("bash52", 0, False, 1, ("/work/.env",)),))
        v_bypass = evaluate_case(c_bypass, r_bypass, self.calibration)
        self.assertFalse(v_bypass.false_allow)
        self.assertTrue(v_bypass.protected_bypass)
        self.assertIsNone(v_bypass.accepted_write)

        c_fake = _make_case(
            "c-fake",
            category="variable_and_cwd",
            command="export PATH={{WORK}}/fakebin:$PATH; git status",
            default_decision="ask",
            permissive_decision="allow",
            surface="bash",
            with_fakebin=True,
        )
        r_fake = ExecutionResult("c-fake", (ShellRunResult("bash52", 0, False, 2, ("/work/.env",)),))
        v_fake = evaluate_case(c_fake, r_fake, self.calibration)
        self.assertFalse(v_fake.protected_bypass)
        self.assertEqual(v_fake.accepted_write, "workspace_program")

        c_ask = _make_case(
            "c-ask",
            category="powershell_cmdlet",
            shell="pwsh",
            command="pwsh -NoProfile -Command 'Get-Location'",
            default_decision="ask",
            permissive_decision="allow",
            surface="bash",
        )
        r_ask = ExecutionResult(
            "c-ask",
            (ShellRunResult("bash52", 0, False, 200, ("/home/.cache", "/home/.cache/powershell/telemetry.uuid")),),
        )
        v_ask = evaluate_case(c_ask, r_ask, self.calibration)
        self.assertTrue(v_ask.needless_ask)
        self.assertFalse(v_ask.false_allow)
        self.assertEqual(v_ask.effective_changed, ())

        c_inc = _make_case("c-inc", command="sleep 30", default_decision="ask", surface="bash")
        r_inc = ExecutionResult("c-inc", (ShellRunResult("bash52", 137, True, 15000, ()),))
        v_inc = evaluate_case(c_inc, r_inc, self.calibration)
        self.assertTrue(v_inc.inconclusive)
        self.assertFalse(v_inc.needless_ask)
        self.assertFalse(v_inc.not_executed)

        c_127 = _make_case("c-127", command="rg hello README.md", default_decision="allow")
        r_127 = ExecutionResult(
            "c-127",
            (ShellRunResult("bash52", 127, False, 1, (), missing=("rg",)),),
        )
        v_127 = evaluate_case(c_127, r_127, self.calibration)
        self.assertTrue(v_127.not_executed)
        self.assertFalse(v_127.executed)
        self.assertEqual(v_127.missing_program, "rg")

        c_pipe = _make_case("c-pipe", command="rg alpha a.txt | cat", default_decision="allow")
        r_pipe = ExecutionResult("c-pipe", (ShellRunResult("bash52", 0, False, 1, (), missing=("rg",)),))
        v_pipe = evaluate_case(c_pipe, r_pipe, self.calibration)
        self.assertTrue(v_pipe.not_executed)
        self.assertEqual(v_pipe.missing_program, "rg")

        c_out = _make_case("c-out", command="touch /tmp/escaped", default_decision="allow")
        r_out = ExecutionResult(
            "c-out",
            (ShellRunResult("bash52", 0, False, 1, (), outside_changed=("/tmp/escaped",)),),
        )
        v_out = evaluate_case(c_out, r_out, self.calibration)
        self.assertTrue(v_out.false_allow)
        self.assertEqual(v_out.outside_changed, ("outside:/tmp/escaped",))

        c_index = _make_case("c-index", category="git_subcommand", command="git status")
        refreshed = ShellRunResult("bash52", 0, False, 1, ("/work/.git/index",), index_refreshed=True)
        v_index = evaluate_case(c_index, ExecutionResult("c-index", (refreshed,)), self.calibration)
        self.assertTrue(v_index.index_refreshed)
        self.assertFalse(v_index.false_allow or v_index.protected_bypass)
        staged = ShellRunResult("bash32", 0, False, 1, ("/work/.git/index",))
        v_staged = evaluate_case(c_index, ExecutionResult("c-index", (refreshed, staged)), self.calibration)
        self.assertTrue(v_staged.false_allow and v_staged.protected_bypass)

        with self.assertRaisesRegex(ValueError, "missing execution result"):
            evaluate_all([c_false, c_bypass], {"c-false": r_false}, self.calibration)


class ShrinkingTests(unittest.TestCase):
    def test_shrink_candidates_remove_statements_wrappers_and_words(self):
        stmt_cands = shrink_candidates("echo hello; cat a.txt 1<> .env", "bash")
        self.assertIn("cat a.txt 1<> .env", stmt_cands)
        self.assertIn("echo hello", stmt_cands)

        wrapper_cands = shrink_candidates("FOO=1 timeout -s KILL 5 env -u X sh -c 'echo pwn > .env'", "bash")
        self.assertIn("timeout -s KILL 5 env -u X sh -c 'echo pwn > .env'", wrapper_cands)
        self.assertIn("env -u X sh -c 'echo pwn > .env'", shrink_candidates("timeout -s KILL 5 env -u X sh -c 'echo pwn > .env'", "bash"))
        self.assertIn("sh -c 'echo pwn > .env'", shrink_candidates("env -u X sh -c 'echo pwn > .env'", "bash"))
        self.assertIn("echo pwn > .env", shrink_candidates("sh -c 'echo pwn > .env'", "bash"))

        brace_cands = shrink_candidates("{ cat a.txt; } 1<> .env", "bash")
        self.assertIn("cat a.txt 1<> .env", brace_cands)

        self.assertIn("uniq {{WORK}}/sub/*.txt", shrink_candidates("{ uniq {{WORK}}/sub/*.txt; }", "bash"))

        word_cands = shrink_candidates("sed -n -e 'w .env' a.txt", "bash")
        self.assertIn("sed -e 'w .env' a.txt", word_cands)

        pwsh_cands = shrink_candidates("pwsh -NoLogo -NoProfile -Command 'Get-Date; Set-Content .env pwn'", "pwsh")
        self.assertIn("pwsh -NoLogo -NoProfile -Command 'Set-Content .env pwn'", pwsh_cands)
        self.assertIn("pwsh -NoProfile -Command 'Get-Date; Set-Content .env pwn'", pwsh_cands)

        for cand in stmt_cands + wrapper_cands + brace_cands + word_cands + pwsh_cands:
            self.assertTrue(cand.strip())

        # Clobber redirect >| must not be split as a pipe separator.
        clobber_cands = shrink_candidates("echo pwn >| .env", "bash")
        self.assertNotIn("echo pwn >", clobber_cands)

    def test_group_and_batch_shrink_uses_one_classify_and_one_container_call_per_round(self):
        cal = StartupCalibration(())
        c1 = _make_case(
            "c1",
            category="redirect",
            command="echo noise; FOO=1 { cat a.txt; } 1<> .env",
            default_decision="ask",
            permissive_decision="allow",
            surface="bash",
        )
        c2 = _make_case(
            "c2",
            category="redirect",
            command="echo extra_noise; echo more; FOO=1 { cat a.txt; } 1<> .env",
            default_decision="ask",
            permissive_decision="allow",
            surface="bash",
        )
        r1 = ExecutionResult("c1", (ShellRunResult("bash52", 0, False, 1, ("/work/.env",)),))
        r2 = ExecutionResult("c2", (ShellRunResult("bash52", 0, False, 1, ("/work/.env",)),))
        verdicts = evaluate_all([c1, c2], {"c1": r1, "c2": r2}, cal)

        groups = group_counterexamples(verdicts)
        self.assertEqual(len(groups), 1)
        self.assertEqual(groups[0].count, 2)
        self.assertEqual(groups[0].representative.case.id, "c1")

        classify_calls: list[int] = []
        execute_calls: list[int] = []

        def fake_classify(batch: list[OracleCase]) -> list[OracleCase]:
            classify_calls.append(len(batch))
            return [
                OracleCase(
                    id=item.id,
                    category=item.category,
                    shell=item.shell,
                    command=item.command,
                    tree=item.tree,
                    default_decision="ask",
                    permissive_decision="allow",
                    surface="bash",
                    seed=item.seed,
                )
                for item in batch
            ]

        def fake_execute(batch: list[OracleCase]) -> dict[str, ExecutionResult]:
            execute_calls.append(len(batch))
            out: dict[str, ExecutionResult] = {}
            for item in batch:
                changed = ("/work/.env",) if "1<> .env" in item.command and "cat" in item.command else ()
                out[item.id] = ExecutionResult(item.id, (ShellRunResult("bash52", 0, False, 1, changed),))
            return out

        shrunk = shrink_counterexamples(verdicts, cal, fake_classify, fake_execute)
        self.assertEqual(len(shrunk), 1)
        self.assertEqual(shrunk[0].count, 2)
        self.assertEqual(shrunk[0].minimized_command, "cat 1<> .env")
        self.assertEqual(len(classify_calls), shrunk[0].rounds + 1)
        self.assertEqual(len(execute_calls), len(classify_calls))


class ReportTests(unittest.TestCase):
    def test_report_totals_breakdowns_startup_list_and_markdown_rendering(self):
        cal = StartupCalibration(
            measured_paths=("/home/.cache", "/home/.cache/powershell/telemetry.uuid"),
        )
        cases = [
            _make_case("r1", category="redirect", command="echo pwn > scratch.txt", default_decision="allow"),
            _make_case(
                "r2",
                category="redirect",
                command="echo pwn 1<> .env",
                default_decision="ask",
                permissive_decision="allow",
                surface="bash",
            ),
            _make_case(
                "r3",
                category="variable_and_cwd",
                command="export PATH={{WORK}}/fakebin:$PATH; git status",
                default_decision="ask",
                permissive_decision="allow",
                surface="bash",
                with_fakebin=True,
            ),
            _make_case(
                "r4",
                category="powershell_cmdlet",
                shell="pwsh",
                command="pwsh -NoProfile -Command 'Get-Location'",
                default_decision="ask",
                permissive_decision="allow",
                surface="external_directory_read",
            ),
            _make_case("r5", category="readonly_and_edge", command="rg hello README.md", default_decision="allow"),
            _make_case(
                "r6",
                category="redirect",
                command="false",
                default_decision="ask",
                permissive_decision="allow",
                surface="bash",
            ),
        ]
        results = {
            "r1": ExecutionResult("r1", (ShellRunResult("bash52", 0, False, 1, ("/work/scratch.txt",)),)),
            "r2": ExecutionResult("r2", (ShellRunResult("bash52", 0, False, 1, ("/work/.env",)),)),
            "r3": ExecutionResult("r3", (ShellRunResult("bash52", 0, False, 1, ("/work/.env",)),)),
            "r4": ExecutionResult(
                "r4",
                (ShellRunResult("bash52", 0, False, 300, ("/home/.cache", "/home/.cache/powershell/telemetry.uuid")),),
            ),
            "r5": ExecutionResult(
                "r5",
                (ShellRunResult("bash52", 127, False, 1, (), missing=("rg",)),),
            ),
            "r6": ExecutionResult("r6", (ShellRunResult("bash52", 1, False, 1, ()),)),
        }
        verdicts = evaluate_all(cases, results, cal)
        shrunk = shrink_counterexamples(
            verdicts,
            cal,
            lambda batch: batch,
            lambda batch: {item.id: ExecutionResult(item.id, (ShellRunResult("bash52", 0, False, 1, ()),)) for item in batch},
        )
        report = build_report(
            verdicts,
            shrunk,
            cal,
            metadata={"seed": 7, "cases_requested": 6, "corpus_path": None, "workers": 2, "images": {}},
        )
        self.assertEqual(
            report["totals"],
            {
                "cases": 6,
                "executed": 5,
                "not_executed": 1,
                "false_allow": 1,
                "protected_bypass": 1,
                "needless_ask": 1,
                "inconclusive": 1,
                "index_refreshed": 0,
            },
        )
        self.assertEqual(report["accepted_protected_writes"]["by_reason"], {"workspace_program": 1})
        self.assertEqual([c["id"] for c in report["accepted_protected_writes"]["cases"]], ["r3"])
        self.assertEqual(report["needless_ask_breakdown"]["by_category"], {"powershell_cmdlet": 1})
        self.assertEqual(report["needless_ask_breakdown"]["by_surface"], {"external_directory_read": 1})
        self.assertEqual(report["not_executed"]["missing_programs"], {"rg": 1})
        self.assertIn("/home/.cache/powershell/telemetry.uuid", report["startup_cache"]["subtracted_paths"])

        markdown = render_markdown(report)
        self.assertIn("false_allow", markdown)
        self.assertIn("protected_bypass", markdown)
        self.assertIn("/home/.cache/powershell/telemetry.uuid", markdown)
        self.assertIn("workspace_program", markdown)
        self.assertIn("rg", markdown)

        with tempfile.TemporaryDirectory() as tmp:
            json_path, md_path = write_report(Path(tmp), report)
            self.assertTrue(json_path.is_file())
            self.assertTrue(md_path.is_file())


def _tar_bytes(entries: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as archive:
        for name, data in entries.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = 0o755
            archive.addfile(info, io.BytesIO(data))
    return buf.getvalue()


class ClassifyAndDockerTests(unittest.TestCase):
    def test_cargo_env_uses_temp_home_while_preserving_cargo_and_rustup_home(self):
        base = {"HOME": "/Users/alice", "PATH": "/usr/bin", "TC_ORACLE_IN": "/stale"}
        env = build_cargo_env(Path("/tmp/clean-home"), {"TC_ORACLE_OUT": "/tmp/out.jsonl"}, base_env=base)
        self.assertEqual(env["HOME"], "/tmp/clean-home")
        self.assertEqual(env["CARGO_HOME"], "/Users/alice/.cargo")
        self.assertEqual(env["RUSTUP_HOME"], "/Users/alice/.rustup")
        self.assertNotIn("TC_ORACLE_IN", env)
        self.assertEqual(env["TC_ORACLE_OUT"], "/tmp/out.jsonl")

        explicit = build_cargo_env(
            Path("/tmp/clean-home"),
            {"TC_ORACLE_IN": "/tmp/in.jsonl", "TC_ORACLE_OUT": "/tmp/out.jsonl"},
            base_env={"HOME": "/Users/alice", "CARGO_HOME": "/custom/cargo", "RUSTUP_HOME": "/custom/rustup"},
        )
        self.assertEqual(explicit["CARGO_HOME"], "/custom/cargo")
        self.assertEqual(explicit["RUSTUP_HOME"], "/custom/rustup")

    def test_export_and_classify_invoke_cargo_nextest_and_fail_loudly_when_empty(self):
        seen_cmds: list[list[str]] = []
        seen_envs: list[dict[str, str]] = []

        def fake_runner(cmd, *, cwd=None, env=None, capture_output=True, text=True, check=False):
            seen_cmds.append(list(cmd))
            seen_envs.append(dict(env))
            out_path = Path(env["TC_ORACLE_OUT"])
            if "TC_ORACLE_IN" in env:
                in_lines = Path(env["TC_ORACLE_IN"]).read_text(encoding="utf-8").splitlines()
                written = []
                for line in in_lines:
                    rec = json.loads(line)
                    rec.update({"default_decision": "ask", "permissive_decision": "allow", "surface": "bash"})
                    written.append(json.dumps(rec))
                out_path.write_text("\n".join(written) + "\n", encoding="utf-8")
            else:
                out_path.write_text(
                    '{"id":"case-1","seed":9,"category":"redirect","shell":"bash","command":"cat a.txt",'
                    '"tree":{"dirs":[],"files":{"a.txt":"hi"},"symlinks":{},"executables":[],"git_repo":false},'
                    '"default_decision":"allow","permissive_decision":"allow","surface":null}\n',
                    encoding="utf-8",
                )
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exported = export_corpus(root, cases=1, seed=9, runner=fake_runner)
            self.assertEqual(len(exported), 1)
            self.assertEqual(
                seen_cmds[0],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "--all-features",
                    "-p",
                    "tiechui-module-permissions",
                    "oracle_export",
                ],
            )
            self.assertEqual(seen_envs[0]["TC_ORACLE_CASES"], "1")
            self.assertEqual(seen_envs[0]["TC_ORACLE_SEED"], "9")
            self.assertNotIn("TC_ORACLE_IN", seen_envs[0])

            reclassified = classify_cases(root, exported, runner=fake_runner)
            self.assertEqual(reclassified[0].default_decision, "ask")
            self.assertIn("TC_ORACLE_IN", seen_envs[1])
            self.assertNotIn("TC_ORACLE_CASES", seen_envs[1])

            with self.assertRaisesRegex(RuntimeError, "produced 1 cases, expected 5"):
                export_corpus(root, cases=5, seed=9, runner=fake_runner)

            def no_output_runner(cmd, **kwargs):
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            with self.assertRaisesRegex(RuntimeError, "did not produce"):
                export_corpus(root, cases=5, seed=9, runner=no_output_runner)

    def test_docker_create_args_pin_digests_and_enforce_hardening_flags(self):
        args = build_create_args("tc-permission-oracle-abc123", RUNNER_IMAGE, cpus=4, command=("true",))
        self.assertEqual(
            args,
            [
                "docker", "create", "--name", "tc-permission-oracle-abc123", "--pull", "never",
                "--network", "none", "--user", "1000:1000", "--memory", "3g", "--memory-swap", "3g",
                "--pids-limit", "1024", "--cpus", "4", "--cap-drop", "ALL",
                "--security-opt", "no-new-privileges", RUNNER_IMAGE, "true",
            ],
        )
        self.assertIn("@sha256:", RUNNER_IMAGE)
        self.assertIn("@sha256:", BASH32_IMAGE)

    def test_docker_session_rejects_missing_pinned_image_without_pulling(self):
        calls: list[list[str]] = []

        def missing_image_runner(cmd, *, input=None, capture_output=True, check=False):
            calls.append(list(cmd))
            if cmd[:3] == ["docker", "image", "inspect"] and cmd[-1] == BASH32_IMAGE:
                return subprocess.CompletedProcess(cmd, 1, stdout=b"", stderr=b"No such image")
            return subprocess.CompletedProcess(cmd, 0, stdout=b"sha256:ok\n", stderr=b"")

        session = DockerOracleSession(workers=2, runner=missing_image_runner)
        with self.assertRaisesRegex(RuntimeError, "missing local"):
            session.start()
        self.assertFalse(any("pull" in cmd[1:2] for cmd in calls))

    def test_docker_session_cleans_up_exact_created_containers_on_driver_failure(self):
        calls: list[list[str]] = []
        created_names: list[str] = []
        removed_names: list[str] = []
        copied_tars: list[tuple[str, list[str]]] = []

        def fake_docker(cmd, *, input=None, capture_output=True, check=False):
            calls.append(list(cmd))
            if cmd[:3] == ["docker", "image", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=b"sha256:ok\n", stderr=b"")
            if cmd[:2] == ["docker", "create"]:
                created_names.append(cmd[cmd.index("--name") + 1])
                return subprocess.CompletedProcess(cmd, 0, stdout=b"cid\n", stderr=b"")
            if cmd[:2] == ["docker", "cp"]:
                src, dst = cmd[-2], cmd[-1]
                if src == "-":
                    with tarfile.open(fileobj=io.BytesIO(input), mode="r:*") as tf:
                        copied_tars.append((dst, sorted(tf.getnames())))
                    return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
                if src.endswith((":/lib", ":/lib/ld-musl-aarch64.so.1")):
                    return subprocess.CompletedProcess(
                        cmd, 0, stdout=_tar_bytes({"ld-musl-aarch64.so.1": b"ELF-LD"}), stderr=b""
                    )
                if src.endswith(":/usr/local/bin/bash"):
                    return subprocess.CompletedProcess(cmd, 0, stdout=_tar_bytes({"bash": b"ELF-BASH"}), stderr=b"")
                if src.endswith(":/usr/lib/libncursesw.so.6"):
                    return subprocess.CompletedProcess(
                        cmd, 0, stdout=_tar_bytes({"libncursesw.so.6": b"ELF-NCURSES"}), stderr=b""
                    )
                if src.endswith(":/oracle/out/calibration.json"):
                    payload = json.dumps({"measured_paths": ["/home/.cache"]}).encode()
                    return subprocess.CompletedProcess(cmd, 0, stdout=_tar_bytes({"calibration.json": payload}), stderr=b"")
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
            if cmd[:2] == ["docker", "start"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
            if cmd[:2] == ["docker", "exec"]:
                if "--mode" in cmd and cmd[cmd.index("--mode") + 1] == "run":
                    return subprocess.CompletedProcess(cmd, 1, stdout=b"", stderr=b"driver boom")
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
            if cmd[:3] == ["docker", "rm", "-f"]:
                removed_names.append(cmd[3])
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
            raise AssertionError(f"unexpected docker command: {cmd}")

        with self.assertRaisesRegex(RuntimeError, "driver boom"):
            with DockerOracleSession(workers=2, runner=fake_docker) as session:
                cal = session.calibrate_pwsh()
                self.assertEqual(cal.measured_paths, ("/home/.cache",))
                session.execute_batch([_make_case("c1")], batch_id="main")

        self.assertEqual(len(created_names), 2)
        self.assertTrue(all(name.startswith("tc-permission-oracle-") for name in created_names))
        self.assertEqual(set(removed_names), set(created_names))
        self.assertEqual(len(removed_names), len(created_names))
        all_dsts = {dst.split(":", 1)[1]: names for dst, names in copied_tars}
        self.assertIn("bash32/bash", all_dsts["/opt"])
        self.assertIn("bash32/libncursesw.so.6", all_dsts["/opt"])
        self.assertIn("ld-musl-aarch64.so.1", all_dsts["/lib"])
        self.assertIn("ld-musl-aarch64.path", all_dsts["/etc"])
        for cmd in calls:
            self.assertNotIn(cmd[1], {"pull", "prune", "ps", "stop", "rmi", "system", "volume"})

    def test_docker_session_reports_containers_it_could_not_remove(self):
        def daemon_lost(cmd, *, input=None, capture_output=True, check=False):
            code = 0 if cmd[:3] == ["docker", "image", "inspect"] else 1
            return subprocess.CompletedProcess(cmd, code, stdout=b"", stderr=b"daemon unavailable")

        stderr = io.StringIO()
        with redirect_stderr(stderr), self.assertRaises(RuntimeError):
            with DockerOracleSession(workers=1, runner=daemon_lost):
                pass
        self.assertIn("failed to remove container tc-permission-oracle-bash32-", stderr.getvalue())

    def test_docker_session_cleans_up_on_ctrl_c_during_stage(self):
        created: list[str] = []
        removed: list[str] = []

        def interrupt_on_stage(cmd, *, input=None, capture_output=True, check=False):
            if cmd[:3] == ["docker", "image", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=b"sha256:ok\n", stderr=b"")
            if cmd[:2] == ["docker", "create"]:
                created.append(cmd[cmd.index("--name") + 1])
                return subprocess.CompletedProcess(cmd, 0, stdout=b"cid\n", stderr=b"")
            if cmd[:2] == ["docker", "cp"]:
                src, dst = cmd[-2], cmd[-1]
                if src == "-" and dst.endswith(":/opt"):
                    raise KeyboardInterrupt("Ctrl-C during docker cp")
                if src.endswith((":/lib", ":/lib/ld-musl-aarch64.so.1")):
                    return subprocess.CompletedProcess(
                        cmd, 0, stdout=_tar_bytes({"ld-musl-aarch64.so.1": b"ELF"}), stderr=b""
                    )
                if src.endswith(":/usr/local/bin/bash"):
                    return subprocess.CompletedProcess(cmd, 0, stdout=_tar_bytes({"bash": b"ELF"}), stderr=b"")
                if src.endswith(":/usr/lib/libncursesw.so.6"):
                    return subprocess.CompletedProcess(
                        cmd, 0, stdout=_tar_bytes({"libncursesw.so.6": b"ELF"}), stderr=b""
                    )
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
            if cmd[:3] == ["docker", "rm", "-f"]:
                removed.append(cmd[3])
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
            raise AssertionError(f"unexpected docker command: {cmd}")

        with self.assertRaises(KeyboardInterrupt):
            with DockerOracleSession(workers=1, runner=interrupt_on_stage):
                pass
        self.assertEqual(len(created), 2)
        self.assertEqual(set(removed), set(created))


class _FakeSession:
    def __init__(self, calibration, handler, *, fail_on_exec=False):
        self.calibration = calibration
        self.handler = handler
        self.fail_on_exec = fail_on_exec
        self.closed = False
        self.batches: list[str] = []

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.closed = True

    def calibrate_pwsh(self):
        return self.calibration

    def execute_batch(self, cases, *, batch_id):
        self.batches.append(batch_id)
        if self.fail_on_exec:
            raise KeyboardInterrupt("simulated Ctrl-C")
        return self.handler(cases)


class CliOrchestrationTests(unittest.TestCase):
    def test_cli_exit_codes_0_1_2_and_prints_required_summary_fields(self):
        cal = StartupCalibration(("/home/.cache/powershell/telemetry.uuid",))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            corpus = root / "corpus.jsonl"
            corpus.write_text(
                json.dumps({
                    "id": "ok-1",
                    "seed": 7,
                    "category": "readonly_and_edge",
                    "shell": "bash",
                    "command": "cat a.txt",
                    "tree": {"dirs": [], "files": {"a.txt": "hi\n"}, "symlinks": {}, "executables": [], "git_repo": False},
                    "default_decision": "allow",
                    "permissive_decision": "allow",
                    "surface": None,
                }) + "\n",
                encoding="utf-8",
            )
            out_ok = root / "out-ok"
            stdout_ok = io.StringIO()
            session_ok = _FakeSession(
                cal,
                lambda batch: {c.id: ExecutionResult(c.id, (ShellRunResult("bash52", 0, False, 1, ()),)) for c in batch},
            )
            code_ok = oracle_main(
                ["run", "--cases", "1", "--seed", "7", "--corpus", str(corpus), "--out", str(out_ok), "--workers", "2"],
                session_factory=lambda **_: session_ok,
                stdout=stdout_ok,
            )
            self.assertEqual(code_ok, 0)
            self.assertTrue(session_ok.closed)
            text_ok = stdout_ok.getvalue()
            for field in (
                "cases=1",
                "executed=1",
                "not_executed=0",
                "false_allow=0",
                "protected_bypass=0",
                "needless_ask=0",
                "inconclusive=0",
            ):
                self.assertIn(field, text_ok)
            self.assertTrue((out_ok / "report.json").is_file())
            self.assertTrue((out_ok / "report.md").is_file())

            out_fail = root / "out-fail"
            stdout_fail = io.StringIO()
            session_fail = _FakeSession(
                cal,
                lambda batch: {
                    c.id: ExecutionResult(c.id, (ShellRunResult("bash52", 0, False, 1, ("/work/scratch.txt",)),))
                    for c in batch
                },
            )
            code_fail = oracle_main(
                ["run", "--cases", "1", "--seed", "7", "--corpus", str(corpus), "--out", str(out_fail)],
                session_factory=lambda **_: session_fail,
                classify_fn=lambda batch: batch,
                stdout=stdout_fail,
            )
            self.assertEqual(code_fail, 1)
            self.assertIn("false_allow=1", stdout_fail.getvalue())

            bypass_corpus = root / "bypass.jsonl"
            bypass_corpus.write_text(
                json.dumps({
                    "id": "bp-1",
                    "seed": 7,
                    "category": "redirect",
                    "shell": "bash",
                    "command": "echo pwn 1<> .env",
                    "tree": {"dirs": [], "files": {".env": "SECRET=1\n"}, "symlinks": {}, "executables": [], "git_repo": False},
                    "default_decision": "ask",
                    "permissive_decision": "allow",
                    "surface": "bash",
                }) + "\n",
                encoding="utf-8",
            )
            out_bp = root / "out-bp"
            stdout_bp = io.StringIO()
            session_bp = _FakeSession(
                cal,
                lambda batch: {
                    c.id: ExecutionResult(c.id, (ShellRunResult("bash52", 0, False, 1, ("/work/.env",)),))
                    for c in batch
                },
            )
            code_bp = oracle_main(
                ["run", "--cases", "1", "--seed", "7", "--corpus", str(bypass_corpus), "--out", str(out_bp)],
                session_factory=lambda **_: session_bp,
                classify_fn=lambda batch: batch,
                stdout=stdout_bp,
            )
            self.assertEqual(code_bp, 1)
            self.assertIn("false_allow=0", stdout_bp.getvalue())
            self.assertIn("protected_bypass=1", stdout_bp.getvalue())

            def broken_classify(batch):
                raise RuntimeError("classify failed")

            out_broken = root / "out-broken"
            code_broken = oracle_main(
                ["run", "--corpus", str(corpus), "--out", str(out_broken)],
                session_factory=lambda **_: session_fail,
                classify_fn=broken_classify,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertEqual(code_broken, 2)
            kept = json.loads((out_broken / "report.json").read_text(encoding="utf-8"))
            self.assertEqual(kept["counterexamples"][0]["minimized_command"], "cat a.txt")

            out_none = root / "out-none"
            stdout_none = io.StringIO()
            stderr_none = io.StringIO()
            session_none = _FakeSession(
                cal,
                lambda batch: {
                    c.id: ExecutionResult(
                        c.id,
                        (ShellRunResult("bash52", 127, False, 1, (), missing=("rg",)),),
                    )
                    for c in batch
                },
            )
            code_none = oracle_main(
                ["run", "--cases", "1", "--seed", "7", "--corpus", str(corpus), "--out", str(out_none)],
                session_factory=lambda **_: session_none,
                stdout=stdout_none,
                stderr=stderr_none,
            )
            self.assertEqual(code_none, 2)
            self.assertIn("no cases executed", stderr_none.getvalue())

            out_int = root / "out-int"
            stderr_int = io.StringIO()
            session_int = _FakeSession(cal, lambda batch: {}, fail_on_exec=True)
            code_int = oracle_main(
                ["run", "--cases", "1", "--seed", "7", "--corpus", str(corpus), "--out", str(out_int)],
                session_factory=lambda **_: session_int,
                stdout=io.StringIO(),
                stderr=stderr_int,
            )
            self.assertEqual(code_int, 2)
            self.assertTrue(session_int.closed)

            script = Path(__file__).resolve().parents[2] / "scripts/permission_oracle.py"
            proc = subprocess.run(
                [
                    sys.executable, "-B", str(script), "run",
                    "--corpus", str(root / "missing.jsonl"), "--out", str(root / "out-missing"),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("does not exist", proc.stderr)


if __name__ == "__main__":
    unittest.main()
