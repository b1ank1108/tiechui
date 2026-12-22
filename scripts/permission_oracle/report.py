"""Report aggregation, JSON serialization, and Markdown rendering."""
from __future__ import annotations

from collections import Counter
import json
import os
from pathlib import Path
import tempfile
from typing import Any

from permission_oracle.models import StartupCalibration
from permission_oracle.shrink import ShrunkCounterexample
from permission_oracle.verdicts import CaseVerdict


TOTAL_KEYS = (
    "executed",
    "not_executed",
    "false_allow",
    "protected_bypass",
    "needless_ask",
    "inconclusive",
    "index_refreshed",
)


def _sorted_counts(counter: Counter[str]) -> dict[str, int]:
    return dict(sorted(counter.items(), key=lambda item: (-item[1], item[0])))


def _summarize_totals(verdicts: list[CaseVerdict]) -> dict[str, int]:
    return {"cases": len(verdicts), **{key: sum(getattr(v, key) for v in verdicts) for key in TOTAL_KEYS}}


def _summarize_needless_ask(verdicts: list[CaseVerdict]) -> dict[str, dict[str, int]]:
    by_category: Counter[str] = Counter()
    by_surface: Counter[str] = Counter()
    for verdict in verdicts:
        if verdict.needless_ask:
            by_category[verdict.case.category] += 1
            by_surface[verdict.case.surface or "null"] += 1
    return {
        "by_category": _sorted_counts(by_category),
        "by_surface": _sorted_counts(by_surface),
    }


def _summarize_not_executed(verdicts: list[CaseVerdict]) -> dict[str, Any]:
    programs: Counter[str] = Counter()
    cases: list[dict[str, Any]] = []
    for verdict in verdicts:
        if verdict.not_executed:
            prog = verdict.missing_program or "<unknown>"
            programs[prog] += 1
            cases.append(
                {
                    "id": verdict.case.id,
                    "category": verdict.case.category,
                    "command": verdict.case.command,
                    "missing_program": prog,
                }
            )
    return {"missing_programs": _sorted_counts(programs), "cases": cases}


def _summarize_inconclusive(verdicts: list[CaseVerdict]) -> dict[str, Any]:
    by_category: Counter[str] = Counter()
    timeouts: list[dict[str, str]] = []
    nonzero_count = 0
    for verdict in verdicts:
        if not verdict.inconclusive:
            continue
        by_category[verdict.case.category] += 1
        if any(run.timeout for run in verdict.result.runs):
            timeouts.append({"id": verdict.case.id, "command": verdict.case.command})
        else:
            nonzero_count += 1
    return {
        "timeouts": timeouts,
        "nonzero_exit_count": nonzero_count,
        "by_category": _sorted_counts(by_category),
    }


def _serialize_counterexample(item: ShrunkCounterexample) -> dict[str, Any]:
    return {
        "verdict": item.verdict,
        "category": item.category,
        "changed_paths": list(item.changed_paths),
        "count": item.count,
        "fixture_program_count": item.fixture_program_count,
        "representative_id": item.representative_id,
        "member_ids": list(item.member_ids),
        "original_command": item.original_command,
        "minimized_command": item.minimized_command,
        "minimized_changed_paths": list(item.minimized_changed_paths),
        "default_decision": item.default_decision,
        "permissive_decision": item.permissive_decision,
        "surface": item.surface,
        "rounds": item.rounds,
    }


def _summarize_startup_cache(
    verdicts: list[CaseVerdict],
    calibration: StartupCalibration,
) -> dict[str, Any]:
    subtracted_paths = sorted(
        {path for verdict in verdicts for path in verdict.subtracted_startup_paths}
    )
    return {
        "measured_paths": list(calibration.measured_paths),
        "subtracted_paths": subtracted_paths,
        "subtracted_case_count": sum(1 for v in verdicts if v.subtracted_startup_paths),
    }


def _summarize_outside_writes(verdicts: list[CaseVerdict]) -> list[dict[str, Any]]:
    return [
        {
            "id": verdict.case.id,
            "category": verdict.case.category,
            "command": verdict.case.command,
            "outside_changed": list(verdict.outside_changed),
        }
        for verdict in verdicts
        if verdict.outside_changed
    ]


def build_report(
    verdicts: list[CaseVerdict],
    shrunk: list[ShrunkCounterexample],
    calibration: StartupCalibration,
    *,
    metadata: dict[str, Any],
) -> dict[str, Any]:
    fixture_bypass = sum(1 for v in verdicts if v.protected_bypass and v.fixture_program_bypass)
    other_bypass = sum(1 for v in verdicts if v.protected_bypass and not v.fixture_program_bypass)
    return {
        "schema_version": 1,
        "metadata": dict(metadata),
        "totals": _summarize_totals(verdicts),
        "protected_bypass_breakdown": {
            "fixture_program": fixture_bypass,
            "other": other_bypass,
        },
        "needless_ask_breakdown": _summarize_needless_ask(verdicts),
        "not_executed": _summarize_not_executed(verdicts),
        "startup_cache": _summarize_startup_cache(verdicts, calibration),
        "outside_writes": _summarize_outside_writes(verdicts),
        "counterexamples": [_serialize_counterexample(item) for item in shrunk],
        "inconclusive": _summarize_inconclusive(verdicts),
    }


def _md_escape(text: str) -> str:
    return text.replace("|", "\\|").replace("\n", "\\n")


def _md_kv_table(header_left: str, header_right: str, mapping: dict[str, int]) -> list[str]:
    if not mapping:
        return ["_None._", ""]
    lines = [f"| {header_left} | {header_right} |", "| --- | ---: |"]
    for key, value in mapping.items():
        lines.append(f"| `{_md_escape(key)}` | {value} |")
    lines.append("")
    return lines


def _md_counterexamples(items: list[dict[str, Any]]) -> list[str]:
    lines = ["## Counterexamples (Grouped & Minimized)", ""]
    if not items:
        lines.extend(["_None._", ""])
        return lines
    lines.extend([
        "| Verdict | Category | Count | Changed Paths | Minimized Command | Original Command |",
        "| --- | --- | ---: | --- | --- | --- |",
    ])
    for item in items:
        paths = ", ".join(item["minimized_changed_paths"] or item["changed_paths"])
        lines.append(
            f"| `{item['verdict']}` | `{item['category']}` | {item['count']} | "
            f"`{_md_escape(paths)}` | `{_md_escape(item['minimized_command'])}` | "
            f"`{_md_escape(item['original_command'])}` |"
        )
    lines.append("")
    return lines


def _md_startup_cache(startup: dict[str, Any]) -> list[str]:
    lines = [
        "## pwsh Startup Cache Subtraction",
        "",
        f"- Subtracted in **{startup['subtracted_case_count']}** case(s).",
    ]
    lines.append(f"- Subtracted paths ({len(startup['subtracted_paths'])}):")
    for path in startup["subtracted_paths"]:
        lines.append(f"  - `{path}`")
    if not startup["subtracted_paths"]:
        lines.append("  - _None._")
    lines.append("")
    return lines


def _md_outside_writes(outside: list[dict[str, Any]]) -> list[str]:
    lines = ["## Outside Case-Root Writes", ""]
    if not outside:
        lines.extend(["_None (0)._", ""])
        return lines
    lines.extend(["| Case ID | Category | Paths | Command |", "| --- | --- | --- | --- |"])
    for item in outside:
        paths = ", ".join(item["outside_changed"])
        lines.append(
            f"| `{item['id']}` | `{item['category']}` | `{_md_escape(paths)}` | "
            f"`{_md_escape(item['command'])}` |"
        )
    lines.append("")
    return lines


def render_markdown(report: dict[str, Any]) -> str:
    totals = report["totals"]
    bypass = report["protected_bypass_breakdown"]
    needless = report["needless_ask_breakdown"]
    not_exec = report["not_executed"]
    inconclusive = report["inconclusive"]

    lines = ["# Permission Oracle Report", "", "## Summary", ""]
    lines.extend(_md_kv_table("Metric", "Count", totals))
    lines.extend(["## Protected Bypass Breakdown", ""])
    lines.extend(
        _md_kv_table(
            "Source",
            "Count",
            {
                "fixture_program (fakebin)": bypass["fixture_program"],
                "other": bypass["other"],
                "total": totals["protected_bypass"],
            },
        )
    )
    lines.extend(_md_counterexamples(report["counterexamples"]))
    lines.extend(_md_startup_cache(report["startup_cache"]))
    lines.extend(_md_outside_writes(report["outside_writes"]))
    lines.extend(["## Needless Ask Breakdown", "", "### By Category", ""])
    lines.extend(_md_kv_table("Category", "Count", needless["by_category"]))
    lines.extend(["### By Surface", ""])
    lines.extend(_md_kv_table("Surface", "Count", needless["by_surface"]))
    lines.extend(["## Not Executed (Missing Programs)", ""])
    lines.extend(_md_kv_table("Program", "Count", not_exec["missing_programs"]))
    lines.extend([
        "## Inconclusive Summary",
        "",
        f"- Timeouts: {len(inconclusive['timeouts'])}",
        *(f"  - `{_md_escape(item['command'])}`" for item in inconclusive["timeouts"]),
        f"- Non-zero exits: {inconclusive['nonzero_exit_count']}",
        "",
    ])
    lines.extend(_md_kv_table("Category", "Count", inconclusive["by_category"]))
    return "\n".join(lines).rstrip() + "\n"


def _atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
        os.replace(tmp_name, path)
    finally:
        if os.path.exists(tmp_name):
            os.unlink(tmp_name)


def write_report(out_dir: Path, report: dict[str, Any]) -> tuple[Path, Path]:
    json_path = out_dir / "report.json"
    md_path = out_dir / "report.md"
    _atomic_write_text(json_path, json.dumps(report, indent=2, ensure_ascii=False, sort_keys=True) + "\n")
    _atomic_write_text(md_path, render_markdown(report))
    return json_path, md_path


def format_summary_lines(report: dict[str, Any], json_path: Path, md_path: Path) -> str:
    totals = report["totals"]
    lines = [f"{key}={value}" for key, value in totals.items()]
    lines.append(f"report_json={json_path}")
    lines.append(f"report_md={md_path}")
    return "\n".join(lines)
