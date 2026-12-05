#!/usr/bin/env bash
# buildwatch verify gate (docs/PLAN.md section 12): fmt --check, clippy -D warnings, test.
# Prints one line: "verify: PASS" or "verify: FAIL <stage> (see <dir>/<stage>.log)".
# Run on the build host, not the desktop. Honours CARGO_TARGET_DIR and CARGO_BUILD_JOBS.
set -u
cd "$(dirname "$0")/.."

out="${CARGO_TARGET_DIR:-target}/verify"
mkdir -p "$out"

run() {
    local stage=$1
    shift
    if ! "$@" >"$out/$stage.log" 2>&1; then
        echo "verify: FAIL $stage (see $out/$stage.log)"
        exit 1
    fi
}

run fmt cargo fmt --all -- --check
run clippy cargo clippy --all-targets --locked -- -D warnings
run test cargo test --all-targets --locked
echo "verify: PASS"
