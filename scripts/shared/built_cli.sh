#!/usr/bin/env bash
# Build the CLI and print the path of the executable this build made, as
# Cargo reports it. The path is never assumed: the profile and the target
# directory can both be configured, and then a usual path such as
# target/debug/morpholog can hold an older binary.
#
# Usage: built_cli.sh [cargo build option...]    (such as --release)
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
messages=$(cargo build --quiet --locked -p morpholog-cli --bin morpholog \
    --message-format=json-render-diagnostics "$@")
python3 -c '
import json, sys

built = [
    message["executable"]
    for message in map(json.loads, filter(str.strip, sys.stdin))
    if message.get("reason") == "compiler-artifact"
    and message["target"]["name"] == "morpholog"
    and message.get("executable")
]
if len(built) != 1:
    sys.exit(f"error: cargo reported {len(built)} morpholog executables, not one: {built}")
print(built[0])
' <<< "$messages"
