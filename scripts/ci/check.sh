#!/usr/bin/env bash
#
# RustPad build and virtual-display GUI test runner.
#
# Usage:
#   bash scripts/ci/check.sh          # Full CI pipeline
#   bash scripts/ci/check.sh --test-failure-fixture  # Only the failing test
#
# Designed to run identically locally and in CI. Requires:
#   - xvfb-run and dbus-run-session (or a real desktop session)
#   - libxtst6 for keyboard input in the performance tests
#   - build-essential pkg-config libgtk-4-dev libgtksourceview-5-dev
#   - Rust stable + rustfmt + clippy
#
# Exit codes:
#   0 — all checks pass
#   1 — one or more checks failed
#
# Environment variables:
#   RUSTPAD_SKIP_SLOW  — set to 1 to skip self-test and GUI checks during dev
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"

# Coloured output helpers
pass() { echo "✓ $*"; }
fail() { echo "✗ $*"; }

EXIT_CODE=0

# Run a command on a display: a fresh Xvfb via xvfb-run when available,
# otherwise the existing DISPLAY (fails clearly if there is none).
with_display() {
    if command -v xvfb-run &>/dev/null; then
        xvfb-run -a -s "-noreset -screen 0 1280x800x24" dbus-run-session -- "$@"
    elif [[ -n "${DISPLAY:-}" ]]; then
        "$@"
    else
        echo "ERROR: no xvfb-run and no DISPLAY; GTK checks cannot run" >&2
        return 1
    fi
}

# ────────────────────────────────────────────────────────────────────────
# Deliberate failure fixture (--test-failure-fixture mode)
# ────────────────────────────────────────────────────────────────────────
if [[ "${1:-}" == "--test-failure-fixture" ]]; then
    echo "=== Deliberate failure fixture ==="
    # Compile a tiny Rust program that panics — this simulates a test
    # that should make CI fail.
    FAIL_DIR=$(mktemp -d)
    cat > "$FAIL_DIR/fail_test.rs" << 'EOF'
#[test]
fn t012_deliberate_failure() {
    panic!("This test is designed to fail and verify CI catches it.");
}
EOF
    # Compile and run it the way the pipeline treats any test: a failing test
    # makes this script exit nonzero. The workflow asserts that it does.
    if ! rustc --edition 2021 --test "$FAIL_DIR/fail_test.rs" -o "$FAIL_DIR/fail_test"; then
        rm -rf "$FAIL_DIR"
        echo "ERROR: could not compile the failure fixture."
        # Exit 0 so the workflow reports that the fixture did not fail as a test.
        exit 0
    fi
    if "$FAIL_DIR/fail_test"; then
        rm -rf "$FAIL_DIR"
        echo "Deliberate failure fixture passed — CI would not detect regressions."
        exit 0
    fi
    rm -rf "$FAIL_DIR"
    fail "Deliberate failing test failed, as expected."
    exit 1
fi

# ────────────────────────────────────────────────────────────────────────
# Isolate desktop settings without hiding the offline Rust toolchain.
PROFILE=$(mktemp -d)
trap 'rm -rf -- "$PROFILE"' EXIT
export XDG_CONFIG_HOME="$PROFILE/config" XDG_DATA_HOME="$PROFILE/data"
export XDG_CACHE_HOME="$PROFILE/cache" XDG_STATE_HOME="$PROFILE/state"
export GSETTINGS_BACKEND=memory

# 1. Formatting check (cargo fmt --check)
# ────────────────────────────────────────────────────────────────────────
echo "=== cargo fmt --all --check ==="
if cargo fmt --all -- --check 2>&1 \
        && cargo fmt --manifest-path spikes/gtk/Cargo.toml -- --check 2>&1; then
    pass "Formatting check passed"
else
    fail "Formatting check failed — run 'cargo fmt' to fix"
    EXIT_CODE=1
fi

# ────────────────────────────────────────────────────────────────────────
# 2. Clippy (warnings denied)
# ────────────────────────────────────────────────────────────────────────
echo "=== cargo clippy --workspace -- -D warnings ==="
if cargo clippy --locked --workspace -- -D warnings 2>&1; then
    pass "Clippy check passed"
else
    fail "Clippy found issues"
    EXIT_CODE=1
fi

# ────────────────────────────────────────────────────────────────────────
# 3. Workspace tests (under xvfb for GTK tests)
# ────────────────────────────────────────────────────────────────────────
echo "=== cargo test --workspace (one thread, under Xvfb) ==="
# Use one thread so GTK initialisation works correctly.
if with_display cargo test --locked --workspace -- --test-threads=1 --nocapture 2>&1; then
    pass "All workspace tests passed"
else
    fail "Some workspace tests failed"
    EXIT_CODE=1
fi

# ────────────────────────────────────────────────────────────────────────
# 4. Release build
# ────────────────────────────────────────────────────────────────────────
echo "=== cargo build --release ==="
if cargo build --locked --release 2>&1; then
    pass "Release build passed"
else
    fail "Release build failed"
    EXIT_CODE=1
fi

# ────────────────────────────────────────────────────────────────────────
# 5. Self-test (--self-test under Xvfb)
# ────────────────────────────────────────────────────────────────────────
echo "=== cargo run --release -- --self-test ==="
if [[ -n "${RUSTPAD_SKIP_SLOW:-}" ]]; then
    echo "SKIP: Self-test skipped (RUSTPAD_SKIP_SLOW=1)"
elif TARGET_DIR=$(cargo metadata --locked --no-deps --format-version 1 \
            | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])') \
        && SELF_TEST_OUT=$(with_display env HOME="$PROFILE" XDG_CONFIG_HOME="$PROFILE/self-test-config" \
            "$TARGET_DIR/release/rustpad" --self-test 2>&1); then
    echo "$SELF_TEST_OUT"
    # The final line is a JSON object; every reported check must be true.
    LAST_LINE=$(tail -n 1 <<<"$SELF_TEST_OUT")
    if python3 -c '
import json, sys
required = set("json_highlight xml_highlight rust_highlight language_override selection_undo xml_mixed_content error_location two_tabs save_reopen dirty_cancel".split())
results = json.load(sys.stdin)
sys.exit(0 if isinstance(results, dict) and required <= results.keys() and all(v is True for v in results.values()) else 1)
' <<<"$LAST_LINE"; then
        pass "Self-test passed"
    else
        fail "Self-test reported a failing check: $LAST_LINE"
        EXIT_CODE=1
    fi
else
    echo "${SELF_TEST_OUT:-}"
    fail "Self-test failed"
    EXIT_CODE=1
fi

# ────────────────────────────────────────────────────────────────────────
# 6. GUI check — real editor window maps under Xvfb (harness suite)
# ────────────────────────────────────────────────────────────────────────
echo "=== GUI check: harness window and editor under Xvfb ==="
if [[ -n "${RUSTPAD_SKIP_SLOW:-}" ]]; then
    echo "SKIP: GUI check skipped (RUSTPAD_SKIP_SLOW=1)"
else
    if with_display cargo test --locked -p rustpad-app --test harness -- --test-threads=1 2>&1; then
        pass "GUI harness passed"
    else
        fail "GUI harness failed"
        EXIT_CODE=1
    fi
fi

# ────────────────────────────────────────────────────────────────────────
# 7. GTK prototype (standalone spike): tests and finite probe
# ────────────────────────────────────────────────────────────────────────
echo "=== GTK prototype test and --probe ==="
if with_display cargo test --locked --manifest-path spikes/gtk/Cargo.toml -- --test-threads=1 2>&1; then
    pass "GTK prototype tests passed"
else
    fail "GTK prototype tests failed"
    EXIT_CODE=1
fi
if [[ -n "${RUSTPAD_SKIP_SLOW:-}" ]]; then
    echo "SKIP: GTK probe skipped (RUSTPAD_SKIP_SLOW=1)"
elif PROBE_OUT=$(with_display cargo run --locked --manifest-path spikes/gtk/Cargo.toml -- --probe 2>&1) \
        && grep -q '^RUSTPAD_PROBE_OK$' <<<"$PROBE_OUT"; then
    echo "$PROBE_OUT"
    pass "GTK probe passed"
else
    echo "${PROBE_OUT:-}"
    fail "GTK probe failed"
    EXIT_CODE=1
fi

# ────────────────────────────────────────────────────────────────────────
# Summary
# ────────────────────────────────────────────────────────────────────────
echo ""
if [ "$EXIT_CODE" -eq 0 ]; then
    echo "✓ All RustPad CI checks passed."
else
    echo "✗ Some RustPad CI checks failed."
fi
exit "$EXIT_CODE"