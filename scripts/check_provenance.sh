#!/usr/bin/env bash
# Holds built files to their signed provenance: each was built by this
# repository's release workflow, on a GitHub-hosted runner, from COMMIT.
# Then shows that the same check refuses a substituted file, and the same
# genuine file when another commit is expected, which is how a file from
# an earlier build would look.
#
#   scripts/check_provenance.sh COMMIT FILE...
#
# Needs a logged-in `gh`. REPO and WORKFLOW may name another project's.
set -euo pipefail

commit="$1"
files=("${@:2}")
REPO="${REPO:-jordan-dimov/morpholog}"
WORKFLOW="${WORKFLOW:-release.yml}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

die() { echo "$*" >&2; exit 1; }

verify() { # FILE COMMIT
    gh attestation verify "$1" --repo "$REPO" \
        --signer-workflow "$REPO/.github/workflows/$WORKFLOW" \
        --deny-self-hosted-runners --source-digest "$2" > "$tmp/out" 2> "$tmp/err"
}

# Refused, and for this reason: a login or a network that failed is not it.
refused() { # WHAT REASON FILE COMMIT
    ! verify "$3" "$4" || die "$1 was accepted"
    grep -qE "$2" "$tmp/err" || die "$1 was refused for another reason: $(cat "$tmp/err")"
    echo "refused, as it must be: $1"
}

[ "${#files[@]}" -gt 0 ] || die "no file to check"
for file in "${files[@]}"; do
    verify "$file" "$commit" || die "$file: $(cat "$tmp/err")"
    echo "built by $WORKFLOW from $commit: $(basename "$file")"
done

cp "${files[0]}" "$tmp/substituted"
echo >> "$tmp/substituted"
# For a file nobody signed, GitHub gives some repositories an empty list and
# others a 404. The genuine files have just passed, so it is not the login.
digest="$(sha256sum "$tmp/substituted" | cut -d' ' -f1)"
refused "a substituted file" "no attestations found|HTTP 404.*/attestations/sha256:$digest" \
    "$tmp/substituted" "$commit"
refused "a genuine file, with another commit expected" "expected SourceRepositoryDigest" \
    "${files[0]}" 0000000000000000000000000000000000000000
