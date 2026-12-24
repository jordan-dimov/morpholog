# Release governance: the project's own checklist as a governed register

Every project has release rules - gate before tag, one commit per
version, every platform's download before the announcement - and they
usually live in a checklist that works until the day someone is tired.
This example turns that checklist into a governed release register:
an inconsistent release record refuses to commit.

The enforcement boundary, stated honestly: the register governs the
RECORD of a release, not yet the release operation. A git tag or a
GitHub release made without proposing anything here is not prevented -
the record would simply be missing, and `inspect claims` would show
it. Moving the operation itself behind the accepted transition (the
announcement intent driving the actual publish through the outbox) is
the later stage, taken only if living under the register for a real
release cycle earns it.

Each rule here has a near-miss in this repository's own history, and
this project's own releases walk it: `scripts/release.sh vX.Y.Z` records
each step only after checking it (CI green on the exact commit, the
tag on that commit, every declared platform's asset present, the
published notes matching the reviewed `release-notes/` file), and
skips any step the register already holds, so a failed run resumes.
It runs only from a clean checkout of the commit being released, and
takes its binary, this programme and the public key from there.
The commands it runs are the ones below.

## The programme at a glance

Claims: the platform matrix (`PlatformDeclared`), green gate runs
(`GateGreen`, append only), tags (`Tagged`, one commit per version,
append only), published downloads (`AssetPublished`), changelog
entries, announcements (`Announced`, append only), the key that signs
the register's seal (`AuditSigningKey`, one key per id), and the
published record (`RecordPublished`, append only).

Invariants: a tag exists only at a gated commit; an announcement never
exists without its tag and changelog.

Transformations: one per checklist step, ending in `announce` - whose
gate demands a download for every declared platform. Why completeness
is a gate rather than an invariant is the example's teaching moment;
the `.morph` walks through it. After the announcement, the record
itself is published (`publish_record`).

Forced no kernel or surface addition: the process domain composes
entirely from existing primitives, which is the point.

## Run it

Static views:

```
morpholog check examples/16_release_governance/release_governance.morph
morpholog inspect controls examples/16_release_governance/release_governance.morph
```

One release, kept in the register end to end (a disposable database;
`MORPH` abbreviates the `.morph` path, `DB` the `--database-url`):

```
morpholog init --database-url $DB
# One declaration per platform the release channel builds for. The
# announce gate below demands an asset for every one of them, so this
# is the step that decides what "complete" means for this release.
for p in linux_x86_64 linux_arm64 macos_arm64; do
  morpholog propose $MORPH declare_platform --actor releaser \
      --args-named "{\"platform\": \"$p\"}" --database-url $DB
done
morpholog propose $MORPH record_gate --actor releaser \
    --args-named '{"version": "v0_0_8", "commit": "commit_abc"}' --database-url $DB
morpholog propose $MORPH tag_release --actor releaser \
    --args-named '{"version": "v0_0_8", "commit": "commit_abc"}' --database-url $DB
for p in linux_x86_64 linux_arm64 macos_arm64; do
  morpholog propose $MORPH publish_asset --actor releaser \
      --args-named "{\"version\": \"v0_0_8\", \"platform\": \"$p\"}" --database-url $DB
done
morpholog propose $MORPH record_changelog --actor releaser \
    --args-named '{"version": "v0_0_8"}' --database-url $DB
morpholog propose $MORPH announce --actor releaser \
    --args-named '{"version": "v0_0_8"}' --database-url $DB
morpholog inspect claims --named $MORPH --database-url $DB
morpholog inspect audit --database-url $DB
morpholog inspect outbox --database-url $DB
```

Propose any step out of order and the refusal names the gate that
turned it away; propose `announce` twice and the replay guard refuses
the second. Leave one platform's `publish_asset` out and `announce`
refuses too - which is the rule doing the work it was written for, now
that the channel builds for more than one platform.

## Check a release's record yourself

From v0.0.20, each release carries the register as it stood after the
announcement: `release-record-vX.Y.Z.pack`, and the seal it is checked
against, `release-record-vX.Y.Z.anchor.json`. The seal is signed by
the key in [`release-register.pub`](release-register.pub). With no
database:

```
morpholog audit verify-pack release-record-vX.Y.Z.pack \
    --anchor-file release-record-vX.Y.Z.anchor.json \
    --require-signatures --require-signing-key release-register.pub
```

Without the last two flags an unsigned pack passes too, so keep them.
A pass shows the record is whole and was sealed by that key: it holds
every step in the order the register admitted them, and nothing in it
changed afterwards. It does not show that CI ran. That is what
`scripts/release.sh` checked before recording the step. The seal
travels beside the pack, so trust in it comes from the key, which you
take from this repository rather than from the release.

The script signs with one key and checks with one key. A record keeps
the key it was signed by, so replacing the key is a reviewed change to
how earlier records are checked, not only a new `authorise_signing_key`:
each record must still be checked against the key it was signed with.

Before it records anything, the next release checks the last one's
record again with its own binary, whatever the register says about it.
It also rehearses the register's whole history under the current
programme and binary, and stops unless every past decision comes out
the same.

## Deliberately not covered

The pull-request lifecycle (review-fix and land-together rules) - that
is a second programme wanting live GitHub events, not hand admission.
Migration and floor claims are not on the register yet, though releases
have shipped migrations since; whether the register should carry them
is open. The platform matrix is monotonic in this first
version: platforms may be added but not retired or temporarily
excluded. And `AssetPublished` is a checklist assertion, not evidence
tying the announcement to particular bytes - a later version can carry
the artifact name and digest, turning "there was an asset" into "these
exact bytes were declared as the asset" with no new language
machinery.
