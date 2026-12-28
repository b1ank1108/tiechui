fmt:
    cargo fmt --all -- --check

lint:
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
    @if git grep --untracked -n 'clippy::unwrap_used' -- ':(glob)crates/*/src/**' ':(glob)modules/*/src/**'; then echo 'ERROR: redundant clippy::unwrap_used allow under src/ (clippy.toml sets allow-unwrap-in-tests = true)' >&2; exit 1; else rc=$?; [ "$rc" -eq 1 ] || exit "$rc"; fi
    @count=$( (git grep --untracked -n 'clippy::too_many_arguments' -- crates/ modules/ || true) | wc -l | tr -d ' '); if [ "$count" -gt 13 ]; then echo "ERROR: clippy::too_many_arguments count ($count) exceeds ratchet cap (13)" >&2; git grep --untracked -n 'clippy::too_many_arguments' -- crates/ modules/ >&2; exit 1; fi

complexity:
    python3 -B scripts/complexity.py

test:
    cargo nextest run --workspace --all-features --locked

deny:
    cargo deny --locked --offline check

schema-check:
    cargo run --locked -p xtask -- schema --check

ts-check:
    cargo run --locked -p xtask -- typescript --check
    @if command -v node >/dev/null 2>&1; then node --test tests/app-server/*.test.ts; else echo 'SKIP TypeScript tests: node is not installed'; fi

pty *cases:
    @if [ -z "${TIECHUI_BIN:-}" ]; then cargo build --locked -p tiechui-cli --bin chui; fi
    python3 -B -m unittest discover -s tests/pty -p 'test_*.py'
    python3 -B tests/pty/smoke.py {{cases}}

packaging-check:
    python3 -B -m unittest discover -s tests/packaging -p 'test_*.py'

session-model count="10000" first_seed="1":
    #!/usr/bin/env bash
    set -euo pipefail
    COUNT="{{count}}"
    FIRST_SEED="{{first_seed}}"
    case "$COUNT" in
        ''|*[!0-9]*) echo "ERROR: count must be a positive integer, got '$COUNT'" >&2; exit 2 ;;
    esac
    if [ "$COUNT" -le 0 ]; then
        echo "ERROR: count must be > 0, got '$COUNT'" >&2
        exit 2
    fi
    case "$FIRST_SEED" in
        ''|*[!0-9]*) echo "ERROR: first_seed must be a non-negative integer, got '$FIRST_SEED'" >&2; exit 2 ;;
    esac
    DEV=""
    MNT=""
    MODEL_TMP=""
    TEST_HOME=""
    CLEANED=0
    cleanup() {
        [ "$CLEANED" -eq 1 ] && return 0
        CLEANED=1
        if [ -n "$MNT" ]; then
            umount "$MNT" 2>/dev/null || diskutil unmount force "$MNT" >/dev/null 2>&1 || true
            rmdir "$MNT" 2>/dev/null || true
        fi
        if [ -n "$DEV" ]; then
            hdiutil detach "$DEV" >/dev/null 2>&1 || hdiutil detach -force "$DEV" >/dev/null 2>&1 || true
        fi
        if [ -n "$MODEL_TMP" ] && [ -z "$DEV" ]; then
            rm -rf "$MODEL_TMP" 2>/dev/null || true
        fi
        if [ -n "$TEST_HOME" ] && [ -z "$DEV" ]; then
            rm -rf "$TEST_HOME" 2>/dev/null || true
        fi
    }
    trap cleanup EXIT
    trap 'cleanup; exit 130' INT
    trap 'cleanup; exit 143' TERM
    trap 'cleanup; exit 129' HUP

    if [ "$(uname -s)" = "Darwin" ]; then
        VOL="tc-sm-$$-$(date +%s)"
        MNT="$(mktemp -d "${TMPDIR:-/tmp}/tc-sm-mnt.XXXXXX")"
        DEV="$(hdiutil attach -nomount ram://1048576 | awk '{print $1}')"
        [ -n "$DEV" ] || { echo "ERROR: failed to attach macOS RAM disk" >&2; exit 1; }
        newfs_hfs -v "$VOL" "$DEV" >/dev/null
        mount -t hfs -o nobrowse "$DEV" "$MNT"
        MODEL_TMP="$(cd "$MNT" && pwd -P)"
    elif [ -d /dev/shm ] && [ -w /dev/shm ]; then
        MODEL_TMP="$(mktemp -d /dev/shm/tc-sm.XXXXXX)"
    else
        MODEL_TMP="$(mktemp -d "${TMPDIR:-/tmp}/tc-sm.XXXXXX")"
    fi

    TEST_HOME="$(mktemp -d "$MODEL_TMP/home.XXXXXX")"
    export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
    export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
    export HOME="$TEST_HOME"
    export TIECHUI_HOME="$TEST_HOME/tiechui"
    export TMPDIR="$MODEL_TMP"
    export TC_SESSION_MODEL_ROOT="$MODEL_TMP"
    export TC_SESSION_MODEL_COUNT="$COUNT"
    export TC_SESSION_MODEL_FIRST_SEED="$FIRST_SEED"

    cargo nextest run --locked --all-features -p tiechui-cli \
        --run-ignored ignored-only --no-tests fail --no-capture \
        -E 'test(=app_server::session_model::run_session_model_suite)'

check: fmt lint complexity test deny schema-check ts-check packaging-check
