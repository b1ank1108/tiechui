fmt:
    cargo fmt --all -- --check

lint:
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
    @if git grep --untracked -n 'clippy::unwrap_used' -- ':(glob)crates/*/src/**' ':(glob)modules/*/src/**'; then echo 'ERROR: redundant clippy::unwrap_used allow under src/ (clippy.toml sets allow-unwrap-in-tests = true)' >&2; exit 1; else rc=$?; [ "$rc" -eq 1 ] || exit "$rc"; fi
    @count=$( (git grep --untracked -n 'clippy::too_many_arguments' -- crates/ modules/ || true) | wc -l | tr -d ' '); if [ "$count" -gt 13 ]; then echo "ERROR: clippy::too_many_arguments count ($count) exceeds ratchet cap (13)" >&2; git grep --untracked -n 'clippy::too_many_arguments' -- crates/ modules/ >&2; exit 1; fi

complexity *args:
    python3 -B scripts/complexity.py {{args}}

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
    cargo build --locked -p tiechui-cli --bin chui
    python3 -B -m unittest discover -s tests/pty -p 'test_*.py'
    python3 -B tests/pty/smoke.py {{cases}}

packaging-check:
    python3 -B -m unittest discover -s tests/packaging -p 'test_*.py'

check: fmt lint complexity test deny schema-check ts-check packaging-check
