fmt:
    cargo fmt --all -- --check

lint:
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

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

check: fmt lint test deny schema-check ts-check packaging-check
