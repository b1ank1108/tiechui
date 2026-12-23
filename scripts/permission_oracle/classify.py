"""Cargo nextest bridge for exporting and classifying permission oracle cases."""
from __future__ import annotations

import os
from pathlib import Path
import subprocess
import tempfile
from typing import Any, Callable, Mapping

from permission_oracle.models import OracleCase, load_corpus, write_jsonl

CARGO_EXPORT_CMD = (
    "cargo",
    "nextest",
    "run",
    "--locked",
    "--all-features",
    "-p",
    "tiechui-module-permissions",
    "oracle_export",
)
_ORACLE_ENV_KEYS = ("TC_ORACLE_IN", "TC_ORACLE_OUT", "TC_ORACLE_CASES", "TC_ORACLE_SEED")


def build_cargo_env(
    temp_home: Path,
    extra: Mapping[str, str],
    *,
    base_env: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """Use an isolated HOME while preserving CARGO_HOME and RUSTUP_HOME."""
    env = dict(os.environ if base_env is None else base_env)
    orig_home = env.get("HOME") or str(Path.home())
    env["CARGO_HOME"] = env.get("CARGO_HOME") or str(Path(orig_home) / ".cargo")
    env["RUSTUP_HOME"] = env.get("RUSTUP_HOME") or str(Path(orig_home) / ".rustup")
    env["HOME"] = str(temp_home)
    for key in _ORACLE_ENV_KEYS:
        env.pop(key, None)
    env.update(extra)
    return env


def _run_cargo_oracle(
    repo_root: Path,
    env: Mapping[str, str],
    runner: Callable[..., Any],
) -> None:
    try:
        proc = runner(
            list(CARGO_EXPORT_CMD),
            cwd=repo_root,
            env=dict(env),
            capture_output=True,
            text=True,
            check=False,
        )
    except FileNotFoundError as err:
        raise RuntimeError("cargo is missing or not on PATH") from err
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        tail = detail[-1000:] if detail else f"exit code {proc.returncode}"
        raise RuntimeError(f"cargo oracle_export failed ({proc.returncode}): {tail}")


def export_corpus(
    repo_root: Path,
    *,
    cases: int,
    seed: int,
    out_path: Path | None = None,
    runner: Callable[..., Any] = subprocess.run,
) -> list[OracleCase]:
    """Export a seeded corpus via cargo nextest oracle_export."""
    if cases <= 0:
        raise ValueError(f"cases must be positive, got {cases}")
    if seed < 0:
        raise ValueError(f"seed must be non-negative, got {seed}")
    with tempfile.TemporaryDirectory(prefix="oracle-export-") as tmp_dir:
        tmp = Path(tmp_dir)
        temp_home = tmp / "home"
        temp_home.mkdir(mode=0o700)
        target_out = out_path if out_path is not None else tmp / "corpus.jsonl"
        if target_out.exists():
            target_out.unlink()
        env = build_cargo_env(
            temp_home,
            {
                "TC_ORACLE_OUT": str(target_out),
                "TC_ORACLE_CASES": str(cases),
                "TC_ORACLE_SEED": str(seed),
            },
        )
        _run_cargo_oracle(repo_root, env, runner)
        if not target_out.is_file():
            raise RuntimeError(f"oracle_export succeeded but did not produce {target_out}")
        corpus = load_corpus(target_out)
        if len(corpus) != cases:
            raise RuntimeError(f"oracle_export produced {len(corpus)} cases, expected {cases}")
        return corpus


def classify_cases(
    repo_root: Path,
    cases: list[OracleCase],
    *,
    runner: Callable[..., Any] = subprocess.run,
) -> list[OracleCase]:
    """Classify candidate cases via TC_ORACLE_IN / TC_ORACLE_OUT in one batch."""
    if not cases:
        return []
    with tempfile.TemporaryDirectory(prefix="oracle-classify-") as tmp_dir:
        tmp = Path(tmp_dir)
        temp_home = tmp / "home"
        temp_home.mkdir(mode=0o700)
        in_path = tmp / "in.jsonl"
        out_path = tmp / "out.jsonl"
        write_jsonl(in_path, (case.to_classify_record() for case in cases))
        env = build_cargo_env(
            temp_home,
            {"TC_ORACLE_IN": str(in_path), "TC_ORACLE_OUT": str(out_path)},
        )
        _run_cargo_oracle(repo_root, env, runner)
        if not out_path.is_file():
            raise RuntimeError(f"oracle_export classify did not produce {out_path}")
        classified = load_corpus(out_path)
    by_id = {item.id: item for item in classified}
    missing = [case.id for case in cases if case.id not in by_id]
    if missing:
        raise RuntimeError(f"oracle_export classify omitted {len(missing)} case(s): {missing[:5]}")
    return [by_id[case.id] for case in cases]
