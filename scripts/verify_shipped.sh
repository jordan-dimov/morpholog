#!/usr/bin/env bash
# Can this executable check a release record that is already public?
#
#   scripts/verify_shipped.sh path/to/morpholog
#
# The release workflow runs it on each platform, on the executable taken
# out of the archive it is about to publish. Needs jq; no database, no
# network and no private key.
#
# The record is v0.0.24's, the first signed one, as published. It stays
# that one: every later executable must still read it.
set -euo pipefail

BIN="$1"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
record="$here/fixtures/release-record-v0.0.24"
key="$here/../examples/16_release_governance/release-register.pub"
checkpoint=sha256:470d4d680cecff76e275cb9a04551c7f8ab47cd9ada8d4eaf9fe9f782204c976
# A public key of nobody's: its private half was thrown away.
stranger=ed25519-pub:eea408eef4457eeb942093d7c7ecf5bc22dabc0a193ec73376c8316fc88a89c8

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# expect WHAT EXIT TEST ANCHOR KEY-FILE - the verdict must exit so and be so.
expect() {
    local what="$1" exit="$2" test="$3" anchor="$4" trusted="$5" status=0
    "$BIN" audit verify-pack "$record.pack" --anchor-file "$anchor" \
        --require-signatures --require-signing-key "$trusted" \
        > "$tmp/verdict.json" 2> "$tmp/said" || status=$?
    if [ "$status" != "$exit" ] \
        || ! jq -e --arg checkpoint "$checkpoint" "$test" "$tmp/verdict.json" > /dev/null; then
        echo "$what: exit $status, not $exit with $test" >&2
        cat "$tmp/verdict.json" "$tmp/said" >&2
        exit 1
    fi
    echo "$what: as expected"
}

expect "the published record" 0 \
    '.passes == true and .verdict.status == "intact" and .verdict.tree_size == 127
        and .verdict.anchor.checkpoint_hash == $checkpoint' \
    "$record.anchor.json" "$key"

# The same record held to an anchor for another history.
jq '.root_hash |= sub("[0-9a-f]{8}$"; "00000000")' "$record.anchor.json" > "$tmp/other.json"
expect "an anchor for another history" 1 \
    '.passes == false and .verdict.status == "anchor_mismatch"' "$tmp/other.json" "$key"

echo "$stranger" > "$tmp/stranger.pub"
expect "a key we do not trust" 1 \
    '.passes == false and .verdict.status == "signing_key_required"' "$record.anchor.json" "$tmp/stranger.pub"
