set shell := ["bash", "-euo", "pipefail", "-c"]

default: check

# Format check
fmt-check:
    cargo fmt --check

# Format in place
fmt:
    cargo fmt

# Clippy lint with warnings denied
clippy:
    cargo clippy --all-targets -- -D warnings

# Run all unit and integration tests
test:
    cargo test

# Run binary smoke test against local mock provider
smoke:
    cargo build
    ./scripts/verify/smoke.sh

# Run PTY Ctrl+C regression probe
ctrlc-probe:
    cargo build
    python3 scripts/verify/ctrlc_probe.py

# Run PTY full-screen TUI regression probe
tui-probe:
    cargo build
    python3 scripts/verify/tui_probe.py

# Full local/CI quality gate
check: fmt-check clippy test smoke

# Build optimized release binary
release:
    cargo build --release

# Marketing site helpers
site-dev:
    cd site && npm run dev

site-build:
    cd site && npm run build
