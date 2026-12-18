#!/usr/bin/env bash
# Local pre-push verification for Morpholog.
#
# Runs the checks CI runs, and bails on the first failure.
#
# Optional env:
#   DATABASE_URL  if set, runs the PG-backed test suites; otherwise
#                 skips them with a note. These suites (and the bench
#                 smoke test) TRUNCATE the morpholog schema on entry, and
#                 several suites create and drop cluster-global roles, so
#                 point this at a DISPOSABLE CLUSTER - never one that also
#                 hosts a real deployment (CONTRIBUTING.md has the
#                 second-port recipe).
#                 Typical local value:
#                   export DATABASE_URL='postgres:///morpholog_dev?port=55432'
#
# Usage:
#   ./scripts/precommit.sh            every check
#   ./scripts/precommit.sh --smoke    only the checks that compile nothing
#                                     (dashes, formatting, kernel purity):
#                                     seconds, before a commit

set -euo pipefail

smoke=false
case "${1:-}" in
    --smoke) smoke=true ;;
    '') ;;
    *) echo "usage: $0 [--smoke]" >&2; exit 2 ;;
esac

# Every cargo step below builds offline (SQLX_OFFLINE=true via
# `.cargo/config.toml`), verifying SQL against the committed `.sqlx/`
# cache with no database. Freshness against the live schema is checked
# separately below when DATABASE_URL is set.

# As CI sets it: the binary's stderr is part of what the tests read.
export RUST_BACKTRACE=short

step() {
    printf '\n=== %s ===\n' "$1"
}

# ----------------------------------------------------------------
# ASCII-only dash check (CI runs this too; here it catches them pre-push).
#
# Per the convention in CLAUDE.md and docs/scope-and-ambition.md:
# never U+2014 (em-dash) or U+2013 (en-dash) in `.md`, `.rs`, or
# `.morph` files. Em-dashes are an AI-output marker, render
# unreliably across terminals, and clutter `grep` / `diff`.
# Catching them locally avoids a red CI run for a typographic slip.
# ----------------------------------------------------------------
step 'ASCII-only dashes'
if git grep -In -e '—' -e '–' -- '*.md' '*.rs' '*.morph'; then
    echo '' >&2
    echo 'Found em-dashes (U+2014) or en-dashes (U+2013) above.' >&2
    echo 'Project rule: use ASCII `-` only in committed text.' >&2
    exit 1
fi

# ----------------------------------------------------------------
# Build & verify suite (mirrors .github/workflows/ci.yml).
# ----------------------------------------------------------------
step 'cargo fmt --all -- --check'
cargo fmt --all -- --check

step 'kernel purity: no ambient clock, randomness or outside world in morpholog-core'
./scripts/kernel_purity.sh

if $smoke; then
    printf '\n=== Smoke checks passed; nothing was compiled. ===\n'
    exit 0
fi

# ----------------------------------------------------------------
# The rest runs in groups. The steps in a group do not depend on each
# other, so they run at once; each keeps its own output, printed in
# order under its usual header when the group is done, and the gate
# fails if any step in it failed. A step that builds with another
# toolchain, or beside another build, has a target directory of its
# own, so no build waits on another's lock.
# ----------------------------------------------------------------
group_dir=$(mktemp -d)
trap 'rm -rf "$group_dir"' EXIT
group_names=()
group_pids=()

# start TITLE FUNCTION: run FUNCTION in the background as one step.
start() {
    local n=${#group_names[@]}
    group_names+=("$1")
    ( "$2" ) > "$group_dir/$n.log" 2>&1 &
    group_pids+=($!)
}

# finish: wait for the group, print each step, fail if any did.
finish() {
    local i rc failed=()
    for i in "${!group_pids[@]}"; do
        rc=0
        wait "${group_pids[$i]}" || rc=$?
        step "${group_names[$i]}"
        cat "$group_dir/$i.log"
        [ "$rc" -eq 0 ] || failed+=("${group_names[$i]}")
    done
    group_names=()
    group_pids=()
    if [ "${#failed[@]}" -gt 0 ]; then
        printf '\nFailed: %s\n' "${failed[@]}" >&2
        exit 1
    fi
}

clippy() {
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
}

rustdoc() {
    CARGO_TARGET_DIR=target/gate-doc RUSTDOCFLAGS='-D warnings' \
        cargo doc --workspace --no-deps --all-features --locked
}

# Never skipped: it needs nothing outside this repository but a pinned
# toolchain and tool, and it names the install command when either is
# missing.
public_api() {
    CARGO_TARGET_DIR=target/gate-public-api ./scripts/public_api.sh
}

rust_floor() {
    local floor installed
    floor=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml","rb"))["workspace"]["package"]["rust-version"])')
    # `rust-version` is two-part ("1.100") while rustup installs three-part
    # ("1.100.0"), so match by prefix - asking rustup for "1.100" directly
    # fails and would make this step skip forever without saying why.
    installed=$(rustup toolchain list | awk '{print $1}' | grep -E "^${floor}(\.|-)" | head -1)
    if [ -n "$installed" ]; then
        CARGO_TARGET_DIR=target/gate-floor \
            cargo "+$installed" check --workspace --all-targets --all-features --locked
    else
        echo "  toolchain $floor not installed; skipping (CI checks it)."
        echo "  Install it with: rustup toolchain install $floor"
    fi
}

audit() {
    cargo audit
}

# The shell twin of `with_connection_defaults`, shared by both scripts and
# pinned against the Rust rule by shell_twin_agreement.rs.
# shellcheck source=shared/sqlx_url.sh
source "$(dirname "${BASH_SOURCE[0]}")/shared/sqlx_url.sh"

sqlx_cache() {
    if [ -z "${DATABASE_URL:-}" ]; then
        echo '  DATABASE_URL not set; skipping (CI checks the cache against the schema).'
    elif ! cargo sqlx --version >/dev/null 2>&1; then
        echo '  sqlx-cli not installed; skipping. Install it with:'
        echo '    cargo install sqlx-cli --version 0.9.1 --no-default-features --features postgres,rustls'
    else
        CARGO_TARGET_DIR=target/gate-sqlx DATABASE_URL="$(sqlx_url "$DATABASE_URL")" \
            SQLX_OFFLINE=false \
            cargo sqlx prepare --workspace --check -- --all-targets --all-features --locked
    fi
}

start 'cargo clippy --workspace --all-targets --all-features --locked -- -D warnings' clippy
start 'RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps --all-features --locked' rustdoc
start 'public Rust API snapshots (scripts/public_api.sh)' public_api
start 'declared Rust floor (cargo check on rust-version)' rust_floor
start 'cargo audit' audit
start 'sqlx offline cache freshness (cargo sqlx prepare --check)' sqlx_cache
finish

# Every test binary, the PG-backed ones each on a database of its own,
# side by side (scripts/test_lanes.sh says how roles are kept apart).
step 'test suites, every crate (scripts/test_lanes.sh)'
if [ -z "${DATABASE_URL:-}" ]; then
    echo '  These suites TRUNCATE the schema and manage cluster-global roles;'
    echo '  point at a disposable cluster (CONTRIBUTING.md has the recipe):'
    echo "    export DATABASE_URL='postgres:///morpholog_dev?port=55432'"
fi
./scripts/test_lanes.sh

TARGET_DIR=$(cargo metadata --format-version 1 --no-deps \
    | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
export TARGET_DIR

# ----------------------------------------------------------------
# `morpholog check` on every .morph file in the tree.
#
# The integration test `check_all_worked_examples_are_well_formed`
# already runs `check` against examples/*/*.morph as part of the
# morpholog-cli test suite, so this is belt-and-braces - but it
# catches a stale .morph file even when DATABASE_URL is unset (and
# the cli test suite is therefore skipped). The `find` picks up
# any .morph elsewhere in the tree too, such as the CLI's test
# fixtures. Each file is checked by the binary the tests built, all
# at once.
# ----------------------------------------------------------------
morph_files() {
    cargo build --quiet --locked -p morpholog-cli
    local files
    files=$(find . -name '*.morph' -not -path './target/*' | sort)
    if [ -z "$files" ]; then
        echo '  No .morph files found; skipping.'
        return
    fi
    printf '%s\n' "$files" | xargs -P "$(nproc)" -I{} sh -c \
        'echo "  $1"; "$2/debug/morpholog" check "$1"' _ {} "$TARGET_DIR"
}

# ----------------------------------------------------------------
# The generated Python client (mirrors the ci.yml python-client job).
#
# The template unit tests run against the same goldens the Rust
# contract test pins; the end-to-end drives the rewritten worked
# embedder against the database. The committed-package drift gate
# itself is a Rust test (generate_e2e), so it ran above either way.
# The CI job pins the declared 3.12 floor; the local run uses
# whatever python3 is on PATH as a smoke test.
# ----------------------------------------------------------------
python_client() {
    if ! command -v python3 >/dev/null 2>&1; then
        echo '  python3 not on PATH; skipping (CI runs this at the 3.12 floor).'
        return
    fi
    python3 -m unittest discover crates/morpholog-cli/templates/python_client/tests
    if [ -z "${DATABASE_URL:-}" ]; then
        echo '  DATABASE_URL not set; skipping the worked-embedder run.'
    elif ! command -v psql >/dev/null 2>&1; then
        echo '  psql not on PATH; skipping the worked-embedder run.'
    else
        MORPHOLOG_BIN="$TARGET_DIR/debug/morpholog" \
            DATABASE_URL="$DATABASE_URL" \
            python3 examples/etrm_embedder/etrm_lifecycle.py >/dev/null
        echo '  worked embedder lifecycle ran end to end.'
    fi
}

# The client seam's types, under the mypy version the script pins.
python_types() {
    ./scripts/python_types.sh
}

# The templates, their tests and the committed package under the ruff
# version the script pins: an embedder's own run finds nothing of ours.
python_lint() {
    ./scripts/python_lint.sh
}

start 'morpholog check on every .morph file' morph_files
start 'generated Python client (unit tests + worked embedder)' python_client
start 'generated Python client types (mypy)' python_types
start 'generated Python client lint (ruff)' python_lint
finish

printf '\n=== All checks passed. ===\n'
