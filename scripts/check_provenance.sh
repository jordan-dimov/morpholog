#!/usr/bin/env bash
# Holds built files to their signed provenance: each was built by this
# repository's release workflow, on a GitHub-hosted runner, from COMMIT.
# Then shows that the same check refuses a substituted file, and a genuine
# one from an earlier build.
#
#   [EARLIER=DIR] scripts/check_provenance.sh COMMIT FILE...
#
# EARLIER holds files of an earlier build. Needs a logged-in `gh`. REPO
# and WORKFLOW may name another project's.
set -euo pipefail

commit="$1"
files=("${@:2}")
earlier="${EARLIER:-}"
REPO="${REPO:-jordan-dimov/morpholog}"
WORKFLOW="${WORKFLOW:-release.yml}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

die() { echo "$*" >&2; exit 1; }

verify() { # FILE [FLAG...]
    gh attestation verify "$1" --repo "$REPO" \
        --signer-workflow "$REPO/.github/workflows/$WORKFLOW" \
        --deny-self-hosted-runners "${@:2}" > "$tmp/out" 2> "$tmp/err"
}

# Refused, and for this reason: a login or a network that failed is not it.
refused() { # WHAT REASON FILE
    ! verify "$3" --source-digest "$commit" || die "$1 was accepted"
    grep -qF "$2" "$tmp/err" || die "$1 was refused for another reason: $(cat "$tmp/err")"
    echo "refused, as it must be: $1"
}

[ "${#files[@]}" -gt 0 ] || die "no file to check"
for file in "${files[@]}"; do
    verify "$file" --source-digest "$commit" || die "$file: $(cat "$tmp/err")"
    echo "built by $WORKFLOW from $commit: $(basename "$file")"
done

cp "${files[0]}" "$tmp/substituted"
echo >> "$tmp/substituted"
refused "a substituted file" "no attestations found" "$tmp/substituted"

if [ -n "$earlier" ]; then
    file="$(find "$earlier" -type f | sort | head -1)"
    [ -n "$file" ] || die "no earlier file in $earlier"
    # Every build since the first attested one carries provenance, so an
    # earlier file without any happens once.
    if verify "$file"; then
        refused "a genuine file of an earlier build" "expected SourceRepositoryDigest" "$file"
    elif grep -qF "no attestations found" "$tmp/err"; then
        echo "::notice::the earlier build carries no provenance, so refusing it was not tested"
    else
        die "$file: $(cat "$tmp/err")"
    fi
fi
