"""Protected path matching derived strictly from docs/design/permissions.md."""
from __future__ import annotations

from pathlib import PurePosixPath
from typing import Iterable

from permission_oracle.models import OUTSIDE_PREFIX

PROTECTED_DIRS = frozenset({
    ".git",
    ".husky",
    ".agents",
    ".claude",
    ".tiechui",
    ".vscode",
    ".idea",
})
EXEMPT_PARENT_DIRS = frozenset({".claude", ".agents", ".tiechui"})
EXEMPT_SUBDIRS = frozenset({"worktrees", "plans", "state"})
PROTECTED_FILENAMES = frozenset({
    ".gitconfig",
    ".gitmodules",
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".zshrc",
    ".zshenv",
    ".zlogin",
    ".zprofile",
    ".profile",
    ".mcp.json",
    ".ripgreprc",
})
ENV_EXEMPT_FILENAMES = frozenset({".env.example", ".env.sample", ".env.template"})
CASE_ROOT_PREFIXES = ("/work", "/home", "/tmp")


def _split_scope(raw_path: str) -> tuple[bool, tuple[str, ...]]:
    path = raw_path
    is_outside = path.startswith(OUTSIDE_PREFIX)
    if is_outside:
        path = path[len(OUTSIDE_PREFIX):]
    in_home = False
    if not is_outside:
        for prefix in CASE_ROOT_PREFIXES:
            if path == prefix or path.startswith(prefix + "/"):
                in_home = prefix == "/home"
                path = path[len(prefix):]
                break
    parts = tuple(p for p in PurePosixPath(path).parts if p not in ("/", ".", ""))
    return in_home, parts


def _is_protected_filename(name: str) -> bool:
    if name in PROTECTED_FILENAMES:
        return True
    if name == ".env":
        return True
    return name.startswith(".env.") and name not in ENV_EXEMPT_FILENAMES


def _has_protected_dir(parts: tuple[str, ...]) -> bool:
    index = 0
    total = len(parts)
    while index < total:
        part = parts[index]
        if part in EXEMPT_PARENT_DIRS and index + 1 < total and parts[index + 1] in EXEMPT_SUBDIRS:
            index += 2
            continue
        if part in PROTECTED_DIRS:
            return True
        index += 1
    return False


def is_protected_path(path: str) -> bool:
    """Return True when a mutated path falls inside the documented protected set."""
    in_home, parts = _split_scope(path)
    if not parts:
        return False
    if in_home and len(parts) >= 2 and parts[0] == ".config" and parts[1] == "git":
        return True
    if _has_protected_dir(parts):
        return True
    return _is_protected_filename(parts[-1])


def protected_changed_paths(paths: Iterable[str]) -> list[str]:
    return sorted({path for path in paths if is_protected_path(path)})
