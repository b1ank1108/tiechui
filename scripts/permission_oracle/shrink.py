"""Counterexample grouping and batched round-by-round shrinking."""
from __future__ import annotations

from dataclasses import dataclass
import re
from typing import Callable

from permission_oracle.models import ExecutionResult, OracleCase, StartupCalibration
from permission_oracle.verdicts import CaseVerdict, evaluate_all

LEADING_ENV_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=(?:'[^']*'|\"(?:\\.|[^\"])*\"|\S+)\s+(.+)$")
BRACE_WRAPPER_RE = re.compile(r"^\{\s+(.+?)\s*;?\s*(?<=[\s;])\}(.*)$")
SUBSHELL_WRAPPER_RE = re.compile(r"^\(\s*(.+?)\s*\)(.*)$")
SHELL_C_WRAPPER_RE = re.compile(r"^(?:sh|bash)\s+-[a-z]*c\s+(.+)$")
PWSH_WRAPPER_RE = re.compile(r"^(pwsh(?:\.exe)?)\s+(.+?)\s+('([^']*)'|\"([^\"]*)\")$")
ENV_SPLIT_FLAG_RE = re.compile(r"^(?:-[a-zA-Z]*S|--split-string)(?:=(.*))?$")


@dataclass(frozen=True)
class CounterexampleGroup:
    verdict: str
    category: str
    changed_paths: tuple[str, ...]
    count: int
    fixture_program_count: int
    member_ids: tuple[str, ...]
    representative: CaseVerdict


@dataclass(frozen=True)
class ShrunkCounterexample:
    verdict: str
    category: str
    changed_paths: tuple[str, ...]
    count: int
    fixture_program_count: int
    member_ids: tuple[str, ...]
    representative_id: str
    original_command: str
    minimized_command: str
    minimized_changed_paths: tuple[str, ...]
    default_decision: str
    permissive_decision: str
    surface: str | None
    rounds: int


def _advance_quote(ch: str, quote: str | None) -> str | None:
    if quote is None and ch in ("'", '"'):
        return ch
    if quote == ch:
        return None
    return quote


def _read_separator(command: str, idx: int) -> str | None:
    pair = command[idx : idx + 2]
    if pair in ("&&", "||"):
        return pair
    ch = command[idx]
    if ch == "|" and idx > 0 and command[idx - 1] == ">":
        return None
    if ch in (";", "|", "\n"):
        return ch
    return None


def _split_top_level_statements(command: str) -> tuple[list[str], list[str]]:
    segments: list[str] = []
    separators: list[str] = []
    quote: str | None = None
    depth = 0
    start = 0
    idx = 0
    length = len(command)
    while idx < length:
        ch = command[idx]
        if ch == "\\" and quote != "'" and idx + 1 < length:
            idx += 2
            continue
        next_quote = _advance_quote(ch, quote)
        if next_quote != quote:
            quote = next_quote
            idx += 1
            continue
        if quote is None:
            depth += (ch in "({") - (ch in ")}")
            sep = _read_separator(command, idx) if depth == 0 else None
            if sep is not None:
                segments.append(command[start:idx].strip())
                separators.append(sep)
                idx += len(sep)
                start = idx
                continue
        idx += 1
    segments.append(command[start:].strip())
    return segments, separators


def _rebuild_without(segments: list[str], separators: list[str], drop_idx: int) -> str:
    kept_segs = [seg for idx, seg in enumerate(segments) if idx != drop_idx and seg]
    if not kept_segs:
        return ""
    sep_idx = min(drop_idx, len(separators) - 1)
    kept_seps = [sep for idx, sep in enumerate(separators) if idx != sep_idx]
    rebuilt = kept_segs[0]
    for seg, sep in zip(kept_segs[1:], kept_seps):
        joiner = f"{sep} " if sep == ";" else f" {sep} "
        rebuilt = f"{rebuilt}{joiner}{seg}"
    return rebuilt.strip()


def _statement_candidates(command: str) -> list[str]:
    segments, separators = _split_top_level_statements(command)
    if len(segments) < 2:
        return []
    candidates: list[str] = [seg for seg in segments if seg]
    for drop_idx in range(len(segments)):
        rebuilt = _rebuild_without(segments, separators, drop_idx)
        if rebuilt:
            candidates.append(rebuilt)
    return candidates


def _flush_token(tokens: list[str], buf: list[str]) -> None:
    if buf:
        tokens.append("".join(buf))
        buf.clear()


def _tokenize(command: str) -> list[str]:
    tokens: list[str] = []
    quote: str | None = None
    buf: list[str] = []
    idx = 0
    length = len(command)
    while idx < length:
        ch = command[idx]
        if ch == "\\" and quote != "'" and idx + 1 < length:
            buf.append(command[idx : idx + 2])
            idx += 2
            continue
        if quote is None and ch.isspace():
            _flush_token(tokens, buf)
        else:
            quote = _advance_quote(ch, quote)
            buf.append(ch)
        idx += 1
    _flush_token(tokens, buf)
    return tokens


def _unquote(token: str) -> str:
    if len(token) >= 2 and token[0] == token[-1] and token[0] in ("'", '"'):
        return token[1:-1]
    return token


def _strip_timeout_wrapper(tokens: list[str]) -> str | None:
    idx = 1
    while idx < len(tokens):
        tok = tokens[idx]
        if tok == "--":
            idx += 1
            break
        if tok in ("-s", "-k", "--signal", "--kill-after"):
            idx += 2
        elif tok.startswith("-"):
            idx += 1
        else:
            break
    if idx + 1 < len(tokens):
        return " ".join(tokens[idx + 1 :])
    return None


def _extract_env_split(tokens: list[str], idx: int, match: re.Match[str]) -> str | None:
    payload = match.group(1)
    if payload is not None:
        return _unquote(payload)
    if idx + 1 >= len(tokens):
        return None
    rest = " ".join(tokens[idx + 2 :])
    return f"{_unquote(tokens[idx + 1])} {rest}".strip()


def _strip_env_wrapper(tokens: list[str]) -> str | None:
    idx = 1
    while idx < len(tokens):
        tok = tokens[idx]
        if tok == "--":
            idx += 1
            break
        split_match = ENV_SPLIT_FLAG_RE.match(tok)
        if split_match:
            return _extract_env_split(tokens, idx, split_match)
        if tok in ("-u", "-C", "--unset", "--chdir"):
            idx += 2
        elif tok.startswith("-") or ("=" in tok and not tok.startswith("=")):
            idx += 1
        else:
            break
    return " ".join(tokens[idx:]) if idx < len(tokens) else None


def _strip_flag_wrapper(tokens: list[str], arg_flags: frozenset[str]) -> str | None:
    idx = 1
    while idx < len(tokens):
        tok = tokens[idx]
        if tok == "--":
            idx += 1
            break
        if tok in arg_flags:
            idx += 2
        elif tok.startswith("-"):
            idx += 1
        else:
            break
    return " ".join(tokens[idx:]) if idx < len(tokens) else None


_STDBUF_ARG_FLAGS = frozenset({"-i", "-o", "-e", "--input", "--output", "--error"})
_NICE_ARG_FLAGS = frozenset({"-n", "--adjustment"})


def _strip_named_wrapper(tokens: list[str]) -> str | None:
    head = tokens[0]
    if head == "timeout":
        return _strip_timeout_wrapper(tokens)
    if head == "env":
        return _strip_env_wrapper(tokens)
    if head == "stdbuf":
        return _strip_flag_wrapper(tokens, _STDBUF_ARG_FLAGS)
    if head == "nice":
        return _strip_flag_wrapper(tokens, _NICE_ARG_FLAGS)
    if head in ("nohup", "command", "exec"):
        return _strip_flag_wrapper(tokens, frozenset())
    return None


def _wrapper_candidates(command: str) -> list[str]:
    candidates: list[str] = []
    env_match = LEADING_ENV_RE.match(command)
    if env_match:
        candidates.append(env_match.group(1).strip())
    for regex in (BRACE_WRAPPER_RE, SUBSHELL_WRAPPER_RE):
        match = regex.match(command)
        if match:
            candidates.append(f"{match.group(1).strip()}{match.group(2)}".strip())
    shell_match = SHELL_C_WRAPPER_RE.match(command)
    if shell_match:
        candidates.append(_unquote(shell_match.group(1).strip()))
    tokens = _tokenize(command)
    if len(tokens) >= 2:
        unwrapped = _strip_named_wrapper(tokens)
        if unwrapped:
            candidates.append(unwrapped.strip())
    return candidates


def _word_drop_candidates(command: str) -> list[str]:
    tokens = _tokenize(command)
    if len(tokens) < 2:
        return []
    candidates: list[str] = []
    for idx in range(len(tokens)):
        candidates.append(" ".join(tokens[:idx] + tokens[idx + 1 :]))
        if tokens[idx].startswith("-") and idx + 1 < len(tokens):
            pair_dropped = " ".join(tokens[:idx] + tokens[idx + 2 :])
            if pair_dropped:
                candidates.append(pair_dropped)
    return candidates


def _pwsh_candidates(command: str) -> list[str]:
    match = PWSH_WRAPPER_RE.match(command)
    if not match:
        return []
    exe, flags_raw, quoted_payload = match.group(1), match.group(2), match.group(3)
    quote_char = quoted_payload[0]
    payload = quoted_payload[1:-1]
    candidates: list[str] = []
    flags = _tokenize(flags_raw)
    for idx in range(len(flags) - 1):
        shorter_flags = " ".join(flags[:idx] + flags[idx + 1 :])
        if shorter_flags:
            candidates.append(f"{exe} {shorter_flags} {quoted_payload}")
    if flags and flags[-1].lower() == "-command":
        compact_flags = " ".join([*flags[:-1], "-c"])
        candidates.append(f"{exe} {compact_flags} {quoted_payload}")
    inner_cands = _statement_candidates(payload) + _word_drop_candidates(payload)
    for inner in inner_cands:
        if inner and quote_char not in inner:
            candidates.append(f"{exe} {flags_raw} {quote_char}{inner}{quote_char}")
    return candidates


def shrink_candidates(command: str, shell: str, *, max_candidates: int = 32) -> list[str]:
    """Generate strictly shorter candidate commands by removing statements, wrappers, and words."""
    raw = command.strip()
    pool = _statement_candidates(raw) + _wrapper_candidates(raw) + _word_drop_candidates(raw)
    if shell == "pwsh" or raw.startswith("pwsh "):
        pool.extend(_pwsh_candidates(raw))
    unique = {cand.strip() for cand in pool if cand.strip() and len(cand.strip()) < len(raw)}
    ordered = sorted(unique, key=lambda item: (len(item), item))
    return ordered[:max_candidates]


def group_counterexamples(verdicts: list[CaseVerdict]) -> list[CounterexampleGroup]:
    """Group counterexamples by (verdict, category, changed_paths) and pick shortest rep."""
    buckets: dict[tuple[str, str, tuple[str, ...]], list[CaseVerdict]] = {}
    for verdict in verdicts:
        if verdict.false_allow:
            key = ("false_allow", verdict.case.category, verdict.effective_changed)
            buckets.setdefault(key, []).append(verdict)
        if verdict.protected_bypass:
            key = ("protected_bypass", verdict.case.category, verdict.protected_changed)
            buckets.setdefault(key, []).append(verdict)
    groups: list[CounterexampleGroup] = []
    for (kind, category, changed_paths), items in sorted(buckets.items()):
        ordered = sorted(items, key=lambda v: (len(v.case.command), v.case.command, v.case.id))
        fixture_count = sum(1 for v in items if kind == "protected_bypass" and v.fixture_program_bypass)
        groups.append(
            CounterexampleGroup(
                verdict=kind,
                category=category,
                changed_paths=changed_paths,
                count=len(items),
                fixture_program_count=fixture_count,
                member_ids=tuple(v.case.id for v in ordered),
                representative=ordered[0],
            )
        )
    return groups


@dataclass
class _ShrinkState:
    group: CounterexampleGroup
    current: CaseVerdict
    tried: set[str]
    rounds: int = 0
    active: bool = True


def _decision_can_reproduce(kind: str, case: OracleCase) -> bool:
    return case.default_decision == "allow" if kind == "false_allow" else case.permissive_decision == "allow"


def _verdict_reproduces(group: CounterexampleGroup, candidate: CaseVerdict) -> bool:
    if group.verdict == "false_allow":
        return candidate.false_allow
    return (
        candidate.protected_bypass
        and candidate.fixture_program_bypass == group.representative.fixture_program_bypass
    )


def _build_round_batch(
    states: list[_ShrinkState],
    round_idx: int,
    max_candidates_per_group: int,
) -> tuple[list[OracleCase], dict[str, int]]:
    batch: list[OracleCase] = []
    owner_by_id: dict[str, int] = {}
    for group_idx, state in enumerate(states):
        if not state.active:
            continue
        rep = state.current.case
        cands = [
            cmd
            for cmd in shrink_candidates(rep.command, rep.shell, max_candidates=max_candidates_per_group)
            if cmd not in state.tried
        ]
        if not cands:
            state.active = False
            continue
        for cand_idx, cmd in enumerate(cands):
            state.tried.add(cmd)
            cid = f"shrink-r{round_idx}-g{group_idx}-c{cand_idx}"
            owner_by_id[cid] = group_idx
            batch.append(
                OracleCase(
                    id=cid,
                    category=rep.category,
                    shell=rep.shell,
                    command=cmd,
                    tree=rep.tree,
                    default_decision=rep.default_decision,
                    permissive_decision=rep.permissive_decision,
                    surface=rep.surface,
                    seed=rep.seed,
                )
            )
    return batch, owner_by_id


def _apply_round_verdicts(
    states: list[_ShrinkState],
    evaluated: list[CaseVerdict],
    owner_by_id: dict[str, int],
) -> None:
    winners: dict[int, CaseVerdict] = {}
    for verdict in evaluated:
        group_idx = owner_by_id[verdict.case.id]
        if not _verdict_reproduces(states[group_idx].group, verdict):
            continue
        prev = winners.get(group_idx)
        key = (len(verdict.case.command), verdict.case.command)
        if prev is None or key < (len(prev.case.command), prev.case.command):
            winners[group_idx] = verdict
    for group_idx, state in enumerate(states):
        if not state.active:
            continue
        winner = winners.get(group_idx)
        if winner is None:
            state.active = False
        else:
            state.current = winner
            state.rounds += 1


def shrink_counterexamples(
    verdicts: list[CaseVerdict],
    calibration: StartupCalibration,
    classify_batch: Callable[[list[OracleCase]], list[OracleCase]],
    execute_batch: Callable[[list[OracleCase]], dict[str, ExecutionResult]],
    *,
    max_rounds: int = 12,
    max_candidates_per_group: int = 32,
) -> list[ShrunkCounterexample]:
    """Shrink one representative per counterexample group, evaluating each round as one batch."""
    groups = group_counterexamples(verdicts)
    if not groups:
        return []
    states = [
        _ShrinkState(group=g, current=g.representative, tried={g.representative.case.command})
        for g in groups
    ]
    for round_idx in range(1, max_rounds + 1):
        batch, owner_by_id = _build_round_batch(states, round_idx, max_candidates_per_group)
        if not batch:
            break
        classified = classify_batch(batch)
        to_execute = [
            item for item in classified if _decision_can_reproduce(states[owner_by_id[item.id]].group.verdict, item)
        ]
        if not to_execute:
            break
        results = execute_batch(to_execute)
        evaluated = evaluate_all(to_execute, results, calibration)
        _apply_round_verdicts(states, evaluated, owner_by_id)
    return [_to_shrunk_record(state) for state in states]


def unshrunk_record(group: CounterexampleGroup) -> ShrunkCounterexample:
    return _to_shrunk_record(_ShrinkState(group=group, current=group.representative, tried=set()))


def _to_shrunk_record(state: _ShrinkState) -> ShrunkCounterexample:
    group = state.group
    best = state.current
    min_paths = best.effective_changed if group.verdict == "false_allow" else best.protected_changed
    return ShrunkCounterexample(
        verdict=group.verdict,
        category=group.category,
        changed_paths=group.changed_paths,
        count=group.count,
        fixture_program_count=group.fixture_program_count,
        member_ids=group.member_ids,
        representative_id=group.representative.case.id,
        original_command=group.representative.case.command,
        minimized_command=best.case.command,
        minimized_changed_paths=min_paths,
        default_decision=best.case.default_decision,
        permissive_decision=best.case.permissive_decision,
        surface=best.case.surface,
        rounds=state.rounds,
    )
