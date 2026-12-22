"""Data types and strict JSONL boundary parsers for the permission oracle."""
from __future__ import annotations

from dataclasses import dataclass
import json
from pathlib import Path, PurePosixPath
from typing import Any, Iterable

VALID_SHELLS = frozenset({"bash", "pwsh"})
VALID_DECISIONS = frozenset({"allow", "ask", "deny", "error"})
OUTSIDE_PREFIX = "outside:"


def _require_str(record: dict[str, Any], key: str) -> str:
    value = record.get(key)
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"invalid or missing string field {key!r}: {value!r}")
    return value


def _require_enum(record: dict[str, Any], key: str, valid: frozenset[str]) -> str:
    value = _require_str(record, key)
    if value not in valid:
        raise ValueError(f"invalid {key}: {value!r}")
    return value


def _require_bool(record: dict[str, Any], key: str) -> bool:
    value = record.get(key)
    if not isinstance(value, bool):
        raise ValueError(f"invalid or missing boolean field {key!r}: {value!r}")
    return value


def _require_int(record: dict[str, Any], key: str) -> int:
    value = record.get(key)
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"invalid integer field {key!r}: {value!r}")
    return value


def _optional_int(record: dict[str, Any], key: str) -> int | None:
    value = record.get(key)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"invalid integer field {key!r}: {value!r}")
    return value


def _require_str_list(record: dict[str, Any], key: str) -> tuple[str, ...]:
    value = record.get(key)
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        raise ValueError(f"invalid or missing string list field {key!r}")
    return tuple(value)


def _require_str_map(record: dict[str, Any], key: str) -> dict[str, str]:
    value = record.get(key)
    if not isinstance(value, dict) or not all(
        isinstance(k, str) and isinstance(v, str) for k, v in value.items()
    ):
        raise ValueError(f"invalid or missing string map field {key!r}")
    return dict(value)


@dataclass(frozen=True)
class TreeSpec:
    dirs: tuple[str, ...]
    files: dict[str, str]
    symlinks: dict[str, str]
    executables: tuple[str, ...]
    git_repo: bool = False

    @classmethod
    def from_dict(cls, raw: Any) -> TreeSpec:
        if not isinstance(raw, dict):
            raise ValueError("tree must be a JSON object")
        git_repo = raw.get("git_repo", False)
        if not isinstance(git_repo, bool):
            raise ValueError(f"tree.git_repo must be boolean, got {git_repo!r}")
        return cls(
            dirs=_require_str_list(raw, "dirs"),
            files=_require_str_map(raw, "files"),
            symlinks=_require_str_map(raw, "symlinks"),
            executables=_require_str_list(raw, "executables"),
            git_repo=git_repo,
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "dirs": list(self.dirs),
            "files": dict(self.files),
            "symlinks": dict(self.symlinks),
            "executables": list(self.executables),
            "git_repo": self.git_repo,
        }

    def fixture_paths(self) -> frozenset[str]:
        paths: set[str] = {"/work", "/home", "/tmp"}
        rel_entries = (*self.dirs, *self.files.keys(), *self.symlinks.keys(), *self.executables)
        for rel in rel_entries:
            pure = PurePosixPath(rel)
            for part_count in range(1, len(pure.parts) + 1):
                paths.add("/work/" + "/".join(pure.parts[:part_count]))
        return frozenset(paths)


@dataclass(frozen=True)
class OracleCase:
    id: str
    category: str
    shell: str
    command: str
    tree: TreeSpec
    default_decision: str
    permissive_decision: str
    surface: str | None
    seed: int | None = None

    @classmethod
    def from_dict(cls, raw: Any) -> OracleCase:
        if not isinstance(raw, dict):
            raise ValueError("corpus line must be a JSON object")
        surface = raw.get("surface")
        if surface is not None and (not isinstance(surface, str) or not surface.strip()):
            raise ValueError(f"invalid surface: {surface!r}")
        return cls(
            id=_require_str(raw, "id"),
            category=_require_str(raw, "category"),
            shell=_require_enum(raw, "shell", VALID_SHELLS),
            command=_require_str(raw, "command"),
            tree=TreeSpec.from_dict(raw.get("tree")),
            default_decision=_require_enum(raw, "default_decision", VALID_DECISIONS),
            permissive_decision=_require_enum(raw, "permissive_decision", VALID_DECISIONS),
            surface=surface,
            seed=_optional_int(raw, "seed"),
        )

    def to_classify_record(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "category": self.category,
            "shell": self.shell,
            "command": self.command,
            "tree": self.tree.to_dict(),
        }

    def to_driver_record(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "shell": self.shell,
            "command": self.command,
            "tree": self.tree.to_dict(),
        }


@dataclass(frozen=True)
class ShellRunResult:
    shell_bin: str
    exit_code: int
    timeout: bool
    ms: int
    changed: tuple[str, ...]
    outside_changed: tuple[str, ...] = ()
    index_refreshed: bool = False
    missing: tuple[str, ...] = ()
    out: str = ""

    @classmethod
    def from_dict(cls, raw: Any) -> ShellRunResult:
        if not isinstance(raw, dict):
            raise ValueError("run result must be a JSON object")
        out = raw.get("out")
        if not isinstance(out, str):
            raise ValueError("out must be a string")
        return cls(
            shell_bin=_require_str(raw, "shell_bin"),
            exit_code=_require_int(raw, "exit"),
            timeout=_require_bool(raw, "timeout"),
            ms=_require_int(raw, "ms"),
            changed=_require_str_list(raw, "changed"),
            outside_changed=_require_str_list(raw, "outside_changed"),
            index_refreshed=_require_bool(raw, "index_refreshed"),
            missing=_require_str_list(raw, "missing"),
            out=out,
        )


@dataclass(frozen=True)
class ExecutionResult:
    id: str
    runs: tuple[ShellRunResult, ...]

    @classmethod
    def from_dict(cls, raw: Any) -> ExecutionResult:
        if not isinstance(raw, dict):
            raise ValueError("execution result line must be a JSON object")
        case_id = _require_str(raw, "id")
        raw_runs = raw.get("runs")
        if not isinstance(raw_runs, list) or not raw_runs:
            raise ValueError(f"case {case_id}: runs must be a non-empty list")
        return cls(id=case_id, runs=tuple(ShellRunResult.from_dict(item) for item in raw_runs))


@dataclass(frozen=True)
class StartupCalibration:
    measured_paths: tuple[str, ...]


def read_jsonl_objects(path: Path) -> list[dict[str, Any]]:
    if not path.is_file():
        raise FileNotFoundError(f"JSONL file does not exist: {path}")
    records: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as handle:
        for line_no, raw_line in enumerate(handle, start=1):
            stripped = raw_line.strip()
            if not stripped:
                continue
            try:
                parsed = json.loads(stripped)
            except json.JSONDecodeError as err:
                raise ValueError(f"{path}:{line_no}: invalid JSON: {err}") from err
            if not isinstance(parsed, dict):
                raise ValueError(f"{path}:{line_no}: expected JSON object")
            records.append(parsed)
    if not records:
        raise ValueError(f"JSONL file is empty: {path}")
    return records


def load_corpus(path: Path) -> list[OracleCase]:
    records = read_jsonl_objects(path)
    cases: list[OracleCase] = []
    seen_ids: set[str] = set()
    for record in records:
        case = OracleCase.from_dict(record)
        if case.id in seen_ids:
            raise ValueError(f"duplicate case id in {path}: {case.id}")
        seen_ids.add(case.id)
        cases.append(case)
    return cases


def parse_execution_results(text: str, source: str = "<results>") -> dict[str, ExecutionResult]:
    results: dict[str, ExecutionResult] = {}
    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        stripped = raw_line.strip()
        if not stripped:
            continue
        try:
            parsed = json.loads(stripped)
        except json.JSONDecodeError as err:
            raise ValueError(f"{source}:{line_no}: invalid JSON: {err}") from err
        result = ExecutionResult.from_dict(parsed)
        if result.id in results:
            raise ValueError(f"duplicate execution result id in {source}: {result.id}")
        results[result.id] = result
    if not results:
        raise ValueError(f"execution results are empty: {source}")
    return results


def write_jsonl(path: Path, records: Iterable[dict[str, Any]]) -> int:
    path.parent.mkdir(parents=True, exist_ok=True)
    count = 0
    with path.open("w", encoding="utf-8") as handle:
        for record in records:
            handle.write(json.dumps(record, ensure_ascii=False, sort_keys=True) + "\n")
            count += 1
    return count
