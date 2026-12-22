"""CLI entrypoint and end-to-end orchestration for the permission oracle."""
from __future__ import annotations

import argparse
from contextlib import contextmanager
from pathlib import Path
import signal
import sys
import tempfile
from typing import Any, Callable, Iterator, Sequence, TextIO

from permission_oracle.classify import classify_cases, export_corpus
from permission_oracle.container import BASH32_IMAGE, RUNNER_IMAGE, DockerOracleSession
from permission_oracle.models import OracleCase, load_corpus
from permission_oracle.report import build_report, format_summary_lines, write_report
from permission_oracle.shrink import group_counterexamples, shrink_counterexamples, unshrunk_record
from permission_oracle.verdicts import evaluate_all

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CASES = 1000
DEFAULT_SEED = 20261222
DEFAULT_WORKERS = 4


def _positive_int(raw: str) -> int:
    try:
        value = int(raw)
    except ValueError as err:
        raise argparse.ArgumentTypeError(f"expected integer, got {raw!r}") from err
    if value <= 0:
        raise argparse.ArgumentTypeError(f"must be > 0, got {value}")
    return value


def _non_negative_int(raw: str) -> int:
    try:
        value = int(raw)
    except ValueError as err:
        raise argparse.ArgumentTypeError(f"expected integer, got {raw!r}") from err
    if value < 0:
        raise argparse.ArgumentTypeError(f"must be >= 0, got {value}")
    return value


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="permission_oracle.py",
        description="Execute shell permission corpus in a hardened disposable container and compare verdicts.",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)
    run_parser = subparsers.add_parser("run", help="Run the permission oracle")
    run_parser.add_argument("--cases", type=_positive_int, default=DEFAULT_CASES)
    run_parser.add_argument("--seed", type=_non_negative_int, default=DEFAULT_SEED)
    run_parser.add_argument("--corpus", type=Path, default=None)
    run_parser.add_argument("--out", type=Path, default=None)
    run_parser.add_argument("--workers", type=_positive_int, default=DEFAULT_WORKERS)
    return parser


@contextmanager
def _sigterm_as_interrupt() -> Iterator[None]:
    def _raise_interrupt(_signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt("terminated by SIGTERM")

    previous = signal.getsignal(signal.SIGTERM)
    try:
        signal.signal(signal.SIGTERM, _raise_interrupt)
    except ValueError:
        yield
        return
    try:
        yield
    finally:
        signal.signal(signal.SIGTERM, previous)


def _resolve_output_dir(requested: Path | None, repo_root: Path) -> Path:
    if requested is not None:
        requested.mkdir(parents=True, exist_ok=True)
        return requested.resolve()
    local_dir = repo_root / ".local"
    local_dir.mkdir(exist_ok=True)
    return Path(tempfile.mkdtemp(prefix="permission-oracle-", dir=local_dir))


def _load_or_export_corpus(
    args: argparse.Namespace,
    out_dir: Path,
    repo_root: Path,
    export_fn: Callable[..., list[OracleCase]],
) -> list[OracleCase]:
    if args.corpus is not None:
        return load_corpus(args.corpus)
    return export_fn(
        repo_root,
        cases=args.cases,
        seed=args.seed,
        out_path=out_dir / "corpus.jsonl",
    )


def _execute_run(
    args: argparse.Namespace,
    *,
    repo_root: Path,
    session_factory: Callable[..., Any],
    export_fn: Callable[..., list[OracleCase]],
    classify_fn: Callable[[list[OracleCase]], list[OracleCase]],
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    out_dir = _resolve_output_dir(args.out, repo_root)
    cases = _load_or_export_corpus(args, out_dir, repo_root, export_fn)
    metadata = {
        "seed": args.seed,
        "cases_requested": args.cases,
        "corpus_path": str(args.corpus) if args.corpus is not None else None,
        "workers": args.workers,
        "images": {"runner": RUNNER_IMAGE, "bash32": BASH32_IMAGE},
    }
    shrink_round = 0
    with session_factory(workers=args.workers) as session:
        calibration = session.calibrate_pwsh()
        results = session.execute_batch(cases, batch_id="initial")
        verdicts = evaluate_all(cases, results, calibration)
        unshrunk = [unshrunk_record(group) for group in group_counterexamples(verdicts)]
        write_report(out_dir, build_report(verdicts, unshrunk, calibration, metadata=metadata))

        def _exec_shrink(batch: list[OracleCase]) -> dict[str, Any]:
            nonlocal shrink_round
            shrink_round += 1
            return session.execute_batch(batch, batch_id=f"shrink-r{shrink_round}")

        shrunk = shrink_counterexamples(verdicts, calibration, classify_fn, _exec_shrink)

    report = build_report(verdicts, shrunk, calibration, metadata=metadata)
    json_path, md_path = write_report(out_dir, report)
    print(format_summary_lines(report, json_path, md_path), file=stdout, flush=True)

    totals = report["totals"]
    if totals["executed"] == 0:
        print("error: no cases executed; refusing to treat run as clean", file=stderr, flush=True)
        return 2
    if totals["false_allow"] > 0 or totals["protected_bypass"] > 0:
        return 1
    return 0


def main(
    argv: Sequence[str] | None = None,
    *,
    repo_root: Path = ROOT,
    session_factory: Callable[..., Any] = DockerOracleSession,
    export_fn: Callable[..., list[OracleCase]] = export_corpus,
    classify_fn: Callable[[list[OracleCase]], list[OracleCase]] | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    out_stream = sys.stdout if stdout is None else stdout
    err_stream = sys.stderr if stderr is None else stderr
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as err:
        return int(err.code) if isinstance(err.code, int) else 2
    effective_classify = classify_fn or (lambda batch: classify_cases(repo_root, batch))
    try:
        with _sigterm_as_interrupt():
            return _execute_run(
                args,
                repo_root=repo_root,
                session_factory=session_factory,
                export_fn=export_fn,
                classify_fn=effective_classify,
                stdout=out_stream,
                stderr=err_stream,
            )
    except BaseException as err:
        print(f"error: {err}", file=err_stream, flush=True)
        return 2
