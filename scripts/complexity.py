#!/usr/bin/env python3
"""Cyclomatic complexity ratchet backed by lizard. Python 3.10+, standard library only."""
import argparse
import bisect
from collections import Counter, defaultdict
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

LIZARD_VERSION = "1.26.2"
MAX_CCN = 9
SCAN_ROOTS = ("crates", "modules", "xtask", "scripts")
BASELINE_REL = Path("scripts/complexity-baseline.json")
FUNC_ROW_RE = re.compile(r"\s*\d+\s+(\d+)\s+\d+\s+\d+\s+\d+\s+(.+)@(\d+)-\d+@(.+)")
SILENCING_RE = re.compile(r"\blizard\s+forgive|generated\s+code", re.IGNORECASE)
UPDATE_HINT = "run python3 -B scripts/complexity.py --update"
INSTALL_HINT = (
    f"install with: pip install lizard=={LIZARD_VERSION} "
    f"(or cache via: uvx lizard@{LIZARD_VERSION})"
)


def git_env():
    return dict(
        os.environ,
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_TERMINAL_PROMPT="0",
    )


def repo_root():
    proc = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        env=git_env(),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0 or not proc.stdout.strip():
        raise RuntimeError(f"failed to locate git repository root: {proc.stderr.strip()}")
    return Path(proc.stdout.strip())


def is_scanned_source(root, rel):
    if not rel.endswith((".rs", ".py")):
        return False
    parts = Path(rel).parts
    if len(parts) >= 4 and parts[0] in ("crates", "modules") and parts[2] == "tests":
        return False
    return (root / rel).is_file()


def discover_files(root):
    proc = subprocess.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", *SCAN_ROOTS],
        cwd=root,
        env=git_env(),
        stdin=subprocess.DEVNULL,
        capture_output=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git ls-files failed: {proc.stderr.decode(errors='replace').strip()}")
    paths = {os.fsdecode(raw).replace("\\", "/") for raw in proc.stdout.split(b"\0") if raw}
    files = sorted(rel for rel in paths if is_scanned_source(root, rel))
    if not files:
        raise RuntimeError(f"no .rs or .py files found under {', '.join(SCAN_ROOTS)}")
    return files


def scan_silencing(root, files):
    findings = []
    for rel in files:
        try:
            text = (root / rel).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as error:
            raise RuntimeError(f"cannot read {rel}: {error}") from error
        for lineno, line in enumerate(text.splitlines(), 1):
            match = SILENCING_RE.search(line)
            if match:
                findings.append(f"{rel}:{lineno}: forbidden lizard silencing marker {match.group(0)!r}")
    return findings


def tool_command():
    lizard = shutil.which("lizard")
    if lizard:
        return [lizard]
    uvx = shutil.which("uvx")
    if uvx:
        return [uvx, "--offline", f"lizard@{LIZARD_VERSION}"]
    raise RuntimeError(f"lizard {LIZARD_VERSION} not found; {INSTALL_HINT}")


def resolve_lizard():
    cmd = tool_command()
    try:
        proc = subprocess.run(
            [*cmd, "--version"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
        )
    except OSError as error:
        raise RuntimeError(f"failed to run lizard: {error}; {INSTALL_HINT}") from error
    reported = proc.stdout.strip()
    if proc.returncode != 0 or reported != LIZARD_VERSION:
        detail = proc.stderr.strip() or reported or f"exit {proc.returncode}"
        raise RuntimeError(f"expected lizard {LIZARD_VERSION}, got {detail!r}; {INSTALL_HINT}")
    return cmd


def parse_functions(text, files):
    listing, found, _ = text.partition(" file analyzed.\n")
    *rows, count = listing.splitlines() or [""]
    if not found or not count.isdigit():
        raise RuntimeError(f"unparseable lizard output: {text[:200]!r}")
    if int(count) != len(files):
        raise RuntimeError(f"lizard analyzed {count} files, expected {len(files)}")
    functions = []
    for row in rows[3:]:
        match = FUNC_ROW_RE.fullmatch(row)
        if not match:
            raise RuntimeError(f"unparseable lizard row: {row!r}")
        ccn, name, lineno, path = match.groups()
        functions.append((path.replace("\\", "/"), int(lineno), name, int(ccn)))
    return functions


def run_lizard(root, tool, files):
    threads = min(os.cpu_count() or 1, 4) if len(files) >= 32 else 1
    with tempfile.TemporaryDirectory(prefix="complexity-") as tmp:
        whitelist = Path(tmp) / "empty-whitelist.txt"
        whitelist.write_text("", encoding="utf-8")
        file_list = Path(tmp) / "files.txt"
        file_list.write_text("\n".join(files) + "\n", encoding="utf-8")
        cmd = [
            *tool, "-i", "-1", "--no-gitignore", "-W", str(whitelist),
            "-f", str(file_list), "-t", str(threads),
        ]
        proc = subprocess.run(
            cmd,
            cwd=root,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
        )
    if proc.returncode != 0 or proc.stderr.strip():
        detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
        raise RuntimeError(f"lizard failed ({proc.returncode}): {detail}; {INSTALL_HINT}")
    try:
        return parse_functions(proc.stdout, files)
    except RuntimeError as error:
        raise RuntimeError(f"{error}; {INSTALL_HINT}") from error


def load_baseline(path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise RuntimeError(f"failed to read baseline {path}: {error}") from error


def save_baseline(path, baseline):
    path.write_text(json.dumps(baseline, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def group_over_limit(functions):
    grouped = defaultdict(lambda: defaultdict(list))
    for path, lineno, name, ccn in functions:
        if ccn > MAX_CCN:
            grouped[path][name].append((ccn, lineno))
    for funcs in grouped.values():
        for items in funcs.values():
            items.sort(key=lambda item: (-item[0], item[1]))
    return grouped


def to_baseline(grouped):
    return {
        path: {name: [ccn for ccn, _ in items] for name, items in sorted(funcs.items())}
        for path, funcs in sorted(grouped.items())
    }


def compare_entry(path, name, curr, base):
    errors = []
    for idx in range(max(len(curr), len(base))):
        if idx >= len(base):
            ccn, lineno = curr[idx]
            errors.append(f"{path}:{lineno}: {name} CCN {ccn} > allowed {MAX_CCN} (not in baseline)")
        elif idx >= len(curr):
            errors.append(
                f"{path}:0: {name} CCN <= {MAX_CCN} < allowed {base[idx]} "
                f"(baseline entry gone; {UPDATE_HINT})"
            )
        elif curr[idx][0] > base[idx]:
            ccn, lineno = curr[idx]
            errors.append(f"{path}:{lineno}: {name} CCN {ccn} > allowed {base[idx]}")
        elif curr[idx][0] < base[idx]:
            ccn, lineno = curr[idx]
            errors.append(
                f"{path}:{lineno}: {name} CCN {ccn} < allowed {base[idx]} "
                f"(baseline stale; {UPDATE_HINT})"
            )
    return errors


def check_strict(grouped, baseline):
    errors = []
    for path in sorted(set(grouped) | set(baseline)):
        curr_funcs = grouped.get(path, {})
        base_funcs = baseline.get(path, {})
        for name in sorted(set(curr_funcs) | set(base_funcs)):
            errors.extend(compare_entry(path, name, curr_funcs.get(name, []), base_funcs.get(name, [])))
    return errors


def match_values(curr, base_asc):
    unmatched = []
    remaining = list(base_asc)
    for item in sorted(curr, key=lambda pair: pair[0]):
        idx = bisect.bisect_left(remaining, item[0])
        if idx < len(remaining):
            remaining.pop(idx)
        else:
            unmatched.append(item)
    return unmatched, remaining


def format_exceeded(name, unmatched, remaining):
    errors = []
    unmatched_desc = sorted(unmatched, key=lambda item: (-item[0], item[1]))
    remaining_desc = sorted(remaining, reverse=True)
    for idx, (ccn, loc) in enumerate(unmatched_desc):
        allowed = remaining_desc[idx] if idx < len(remaining_desc) else MAX_CCN
        path, lineno = loc
        errors.append(f"{path}:{lineno}: {name} CCN {ccn} > allowed {allowed}")
    return errors


def moved_away(remaining, base_count, still_present):
    """Entries that can have moved to another file; an improved function still in place cannot."""
    return remaining[-(base_count - still_present):] if still_present < base_count else []


def collect_update_deltas(grouped, baseline, present):
    errors = []
    added_by_name = defaultdict(list)
    removed_by_name = defaultdict(list)
    for path in sorted(set(grouped) | set(baseline)):
        curr_funcs = grouped.get(path, {})
        base_funcs = baseline.get(path, {})
        for name in sorted(set(curr_funcs) | set(base_funcs)):
            curr = [(ccn, (path, lineno)) for ccn, lineno in curr_funcs.get(name, [])]
            unmatched, remaining = match_values(curr, sorted(base_funcs.get(name, [])))
            if unmatched and remaining:
                errors.extend(format_exceeded(name, unmatched, remaining))
            elif unmatched:
                added_by_name[name].extend(unmatched)
            elif remaining:
                removed_by_name[name].extend(
                    moved_away(remaining, len(base_funcs[name]), present[path, name])
                )
    return errors, added_by_name, removed_by_name


def check_update(functions, grouped, baseline):
    present = Counter((path, name) for path, _, name, _ in functions)
    errors, added_by_name, removed_by_name = collect_update_deltas(grouped, baseline, present)
    for name in sorted(added_by_name):
        unmatched, remaining = match_values(added_by_name[name], sorted(removed_by_name[name]))
        errors.extend(format_exceeded(name, unmatched, remaining))
    return errors


def run_check(update):
    root = repo_root()
    baseline_path = root / BASELINE_REL
    baseline = load_baseline(baseline_path)
    files = discover_files(root)
    silencing = scan_silencing(root, files)
    if silencing:
        return silencing, None
    tool = resolve_lizard()
    functions = run_lizard(root, tool, files)
    grouped = group_over_limit(functions)
    errors = check_update(functions, grouped, baseline) if update else check_strict(grouped, baseline)
    if errors:
        return errors, None
    if update:
        save_baseline(baseline_path, to_baseline(grouped))
    over_count = sum(len(items) for funcs in grouped.values() for items in funcs.values())
    max_ccn = max((ccn for _, _, _, ccn in functions), default=0)
    return [], f"complexity: {len(files)} files, {over_count} over-limit functions, max CCN {max_ccn}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--update", action="store_true",
                        help="rewrite baseline when no function gets worse")
    args = parser.parse_args()
    try:
        errors, summary = run_check(args.update)
    except RuntimeError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    if errors:
        for line in errors:
            print(line, file=sys.stderr)
        return 1
    print(summary)
    return 0


if __name__ == "__main__":
    sys.exit(main())
