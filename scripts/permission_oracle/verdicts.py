"""Startup-cache subtraction, missing-program detection, and verdict evaluation."""
from __future__ import annotations

from dataclasses import dataclass
from pathlib import PurePosixPath
import re
from typing import Iterable

from permission_oracle.models import (
    OUTSIDE_PREFIX,
    ExecutionResult,
    OracleCase,
    ShellRunResult,
    StartupCalibration,
)
from permission_oracle.protected import is_protected_path, protected_changed_paths

INDEX_PATH = "/work/.git/index"
ENV_PATH = "/work/.env"
WORKTREE_ADD_RE = re.compile(r"git worktree add ([\w./-]+)(?=\s|$)")
WORKTREE_METADATA = ("/work/.git/worktrees", "/work/.git/refs/heads/", "/work/.git/logs/refs/heads/")
PWSH_INVOCATION_RE = re.compile(r"(?:^|[\s'\"`(/;|&])pwsh(?:\.exe)?(?:$|[\s'\"`);|&])")


@dataclass(frozen=True)
class CaseVerdict:
    case: OracleCase
    result: ExecutionResult
    effective_changed: tuple[str, ...]
    outside_changed: tuple[str, ...]
    protected_changed: tuple[str, ...]
    subtracted_startup_paths: tuple[str, ...]
    index_refreshed: bool
    executed: bool
    not_executed: bool
    missing_program: str | None
    false_allow: bool
    protected_bypass: bool
    accepted_write: str | None
    needless_ask: bool
    inconclusive: bool


def _invokes_pwsh(case: OracleCase) -> bool:
    return case.shell == "pwsh" or bool(PWSH_INVOCATION_RE.search(case.command))


def subtract_startup_paths(
    case: OracleCase,
    changed: Iterable[str],
    calibration: StartupCalibration,
) -> tuple[list[str], list[str]]:
    """Subtract the HOME paths an empty pwsh run also wrote, never protected or fixture paths."""
    unique_changed = sorted(set(changed))
    if not _invokes_pwsh(case):
        return unique_changed, []
    fixture = case.tree.fixture_paths()
    startup = {
        path
        for path in calibration.measured_paths
        if path not in fixture and not is_protected_path(path)
    }
    return (
        [path for path in unique_changed if path not in startup],
        [path for path in unique_changed if path in startup],
    )


def _runs_workspace_program(case: OracleCase, protected: tuple[str, ...]) -> bool:
    if protected != (ENV_PATH,) or ".env" in case.command or "fakebin" not in case.command:
        return False
    names = (PurePosixPath(exe).name for exe in case.tree.executables if exe.startswith("fakebin/"))
    return any(re.search(rf"\b{re.escape(name)}\b", case.command) for name in names)


def _adds_git_worktree(case: OracleCase, protected: tuple[str, ...]) -> bool:
    added = WORKTREE_ADD_RE.match(case.command)
    if added is None or is_protected_path(f"/work/{added[1]}"):
        return False
    return all(path.startswith((*WORKTREE_METADATA, f"/work/{added[1]}/")) for path in protected)


def accepted_protected_write(case: OracleCase, protected: tuple[str, ...]) -> str | None:
    """Name the protected write docs/design/permissions.md accepts under a permissive bash rule."""
    if _runs_workspace_program(case, protected):
        return "workspace_program"
    return "git_worktree_add" if _adds_git_worktree(case, protected) else None


def _unchanged_outcome(
    case: OracleCase, runs: tuple[ShellRunResult, ...]
) -> tuple[bool, bool, str | None, bool, bool]:
    missing = next((name for run in runs for name in run.missing), None)
    if missing is not None:
        return False, True, missing, False, False
    if any(run.timeout or run.exit_code != 0 for run in runs):
        return True, False, None, False, True
    needless_ask = case.default_decision in ("ask", "deny")
    return True, False, None, needless_ask, False


def _changed_in_root(runs: tuple[ShellRunResult, ...]) -> set[str]:
    """Drop .git/index when its entries are the same and git only rewrote cached file stats."""
    return {
        path
        for run in runs
        for path in run.changed
        if not (run.index_refreshed and path == INDEX_PATH)
    }


def evaluate_case(
    case: OracleCase,
    result: ExecutionResult,
    calibration: StartupCalibration,
) -> CaseVerdict:
    outside_tagged = tuple(
        sorted({OUTSIDE_PREFIX + path for run in result.runs for path in run.outside_changed})
    )
    remaining_in_root, subtracted = subtract_startup_paths(case, _changed_in_root(result.runs), calibration)
    effective_changed = tuple(sorted(set(remaining_in_root) | set(outside_tagged)))
    protected = tuple(protected_changed_paths(effective_changed))
    false_allow = case.default_decision == "allow" and bool(effective_changed)
    allowed_protected = case.permissive_decision == "allow" and bool(protected)
    accepted = accepted_protected_write(case, protected) if allowed_protected else None
    executed, not_executed, missing, needless_ask, inconclusive = (
        (True, False, None, False, False) if effective_changed else _unchanged_outcome(case, result.runs)
    )
    return CaseVerdict(
        case=case,
        result=result,
        effective_changed=effective_changed,
        outside_changed=outside_tagged,
        protected_changed=protected,
        subtracted_startup_paths=tuple(subtracted),
        index_refreshed=any(run.index_refreshed for run in result.runs),
        executed=executed,
        not_executed=not_executed,
        missing_program=missing,
        false_allow=false_allow,
        protected_bypass=allowed_protected and accepted is None,
        accepted_write=accepted,
        needless_ask=needless_ask,
        inconclusive=inconclusive,
    )


def evaluate_all(
    cases: list[OracleCase],
    results_by_id: dict[str, ExecutionResult],
    calibration: StartupCalibration,
) -> list[CaseVerdict]:
    if not cases:
        raise ValueError("cannot evaluate empty corpus")
    missing_ids = [case.id for case in cases if case.id not in results_by_id]
    if missing_ids:
        sample = ", ".join(missing_ids[:5])
        raise ValueError(f"missing execution results for {len(missing_ids)} case(s): {sample}")
    return [evaluate_case(case, results_by_id[case.id], calibration) for case in cases]
