"""The subprocess adapter: one method per pinned CLI surface entry.

The load-bearing rule is output discrimination: every DECIDED result
arrives on stdout - a committed or rejected outcome (exit 1 flags the
rejection, but the receipt is still the result), a schema, an outbox
row, a check report. For a read, empty stdout is an operational failure
and raises ``MorphologError``. For a proposal, only the binary's own
statement - a decided envelope or a coded error object - settles the
outcome; anything else raises ``MorphologOutcomeUnknown``.

This module never imports the generated ``models``; ``submit`` and
``submit_all`` take any ``Request``, the protocol naming what every
generated request model carries (the ``TRANSFORMATION`` class attribute
and the ``to_args_named`` method), so the static and generated halves
of the package meet only at that seam.
"""

from __future__ import annotations

import contextlib
import json
import os
import subprocess
import threading
import tempfile
from typing import IO, Callable, ClassVar, Protocol, Sequence, TypeVar

from . import envelopes

_Verdict = TypeVar("_Verdict")
_T = TypeVar("_T")


class Request(Protocol):
    """A generated request model: its class names the transformation,
    its fields encode themselves."""

    TRANSFORMATION: ClassVar[str]

    def to_args_named(self) -> dict[str, object]: ...


# Flags whose VALUE is a credential. It must never appear in a raised
# message: these are structured-logged and may be reflected to a caller.
_CREDENTIAL_FLAGS = frozenset({"--database-url"})


def _redact_argv(args: list[str]) -> str:
    """Join an argv for an error message, masking the value after any
    credential-bearing flag. The rest of the argv is safe to echo."""
    parts: list[str] = []
    redact_next = False
    for arg in args:
        if redact_next:
            parts.append("<redacted>")
            redact_next = False
        else:
            parts.append(arg)
            redact_next = arg in _CREDENTIAL_FLAGS
    return " ".join(parts)


def _act_rows(acts: Sequence[tuple[Request, str]]) -> list[dict[str, object]]:
    """The batch rows ``transact`` takes, one per (request, actor)."""
    return [
        {
            "transformation": request.TRANSFORMATION,
            "actor": actor,
            "args_named": request.to_args_named(),
        }
        for request, actor in acts
    ]


def _text(output: str | bytes | None) -> str:
    """Output captured from a killed child arrives as bytes."""
    if output is None:
        return ""
    if isinstance(output, bytes):
        return output.decode("utf-8", "replace")
    return output


class MorphologError(RuntimeError):
    """An operational failure from the CLI - distinct from a lawful
    business rejection, which is a decided outcome on stdout."""

    #: Whether re-submitting the same request is known to be safe. False
    #: for every error but a ``serialization_failure`` or
    #: ``deadlock_detected`` receipt and a checkpoint's
    #: ``transition_not_covered`` refusal: an unknown outcome may already
    #: have committed, and any other failure needs its cause fixed first.
    #: The one retry predicate.
    retriable: bool = False


class MorphologRequestError(MorphologError):
    """A per-request error receipt with its stable ``code``: the request
    was received, classified, and refused, and the session (or the
    one-shot binary) did nothing durable. ``serialization_failure`` and
    ``deadlock_detected`` are re-submittable as is - ``retriable`` says
    so; ``not_committed`` once its cause is fixed; every other code is
    the request's own fault.
    ``row`` is the session request number, or ``None`` for a one-shot
    ``propose``, ``transact`` or a batch refused before its first row.
    ``check``, ``migrate`` and ``provision_indexes`` raise it with one of
    ``envelopes.PREFLIGHT_CODES`` when they could not produce a report.
    ``kind`` names the kernel error on a ``kernel_error``, and is ``None``
    on every other code. ``parameter`` is the one request key an
    ``invalid_arguments`` points at, when the binary could name one."""

    def __init__(
        self,
        code: str,
        error: str,
        row: int | None = None,
        kind: str | None = None,
        parameter: str | None = None,
    ) -> None:
        where = f"session request {row}" if row is not None else "request"
        super().__init__(f"{where} refused ({code}): {error}")
        self.code = code
        self.error = error
        self.row = row
        self.kind = kind
        self.parameter = parameter

    @property
    def retriable(self) -> bool:  # type: ignore[override]
        return self.code in envelopes.RETRIABLE_CODES


class MorphologNotCovered(MorphologError):
    """``audit_checkpoint(covering=...)`` refused: the transition is
    committed but outside the stable prefix that run could checkpoint.
    Nothing was recorded, so the call is safe to repeat after the prefix
    advances. An id the log does not hold is a plain ``MorphologError``."""

    retriable = True

    def __init__(self, refusal: envelopes.CheckpointRefusal) -> None:
        super().__init__(refusal.error)
        self.code = refusal.code
        self.transition_id = refusal.transition_id
        self.tree_size = refusal.tree_size


class MorphologWitnessFailed(MorphologError):
    """``audit_checkpoint(witnesses=...)`` or ``audit_witness`` recorded
    the checkpoint and stored every witness that arrived, and at least
    one authority did not answer with one. ``checkpoint`` is the head as
    now stored, so the caller sees which witnesses did land; the message
    is the binary's own account of each failed authority and the command
    that retries exactly those. Repeating the witness call for the same
    tree size adds to the recorded head and never records a checkpoint,
    and a proof already stored is not stored twice, so the retry is safe;
    whether the authority answers next time is its own affair. A head
    short of the witnesses it needs is not a witnessed close."""

    retriable = True

    def __init__(self, checkpoint: envelopes.Checkpoint, stderr: str) -> None:
        super().__init__(
            f"the checkpoint at tree size {checkpoint.tree_size} is recorded, "
            f"but a witness submission failed:\n{stderr}"
        )
        self.checkpoint = checkpoint


class MorphologTimeout(MorphologError):
    """The binary did not finish within the client's timeout and was
    killed. Operational for a read; for a proposal the caller must not
    assume nothing changed, since the kill can land after COMMIT was
    sent - ``propose`` re-raises it as ``MorphologOutcomeUnknown``.
    ``stdout`` and ``stderr`` hold what the binary printed before it
    was killed, which a batch needs to know which rows finished."""

    def __init__(self, message: str, stdout: str = "", stderr: str = "") -> None:
        super().__init__(message)
        self.stdout = stdout
        self.stderr = stderr


class MorphologBatchIncomplete(MorphologError):
    """A batch without a trustworthy receipt for every row. ``receipts``
    are the rows that finished, each decided as its receipt says. The
    rows in ``unknown_rows`` may have committed: read the record before
    re-submitting them. The rows in ``not_attempted`` never ran.

    If the binary stopped - killed, timed out, crashed, or aborted
    without a receipt - one row was in flight, so ``unknown_rows`` holds
    that row and ``not_attempted`` the rest. If instead a receipt could
    not be trusted - a line that does not parse, an out-of-order row, an
    unpublished code, or a clean exit short of receipts - the binary may
    have gone on, so every row from there is unknown and none is known
    not to have run. Rows are 1-based positions in the list passed to
    ``propose_batch``."""

    def __init__(
        self,
        receipts: list[envelopes.BatchReceipt],
        unknown_rows: list[int],
        not_attempted: list[int],
        detail: str,
    ) -> None:
        super().__init__(
            f"batch incomplete: {len(receipts)} row(s) finished, "
            f"{len(unknown_rows)} unknown from row {unknown_rows[0]} - read the "
            f"record before re-submitting them, {len(not_attempted)} not attempted:"
            f"\n{detail}"
        )
        self.receipts = receipts
        self.unknown_rows = unknown_rows
        self.not_attempted = not_attempted


class MorphologOutcomeUnknown(MorphologError):
    """A proposal was submitted and its commit outcome cannot be proven.
    Either no trustworthy response arrived (a session died, hung, or
    answered garbage after the request was written), or the runtime
    itself reported ``commit_outcome_unknown``: the database connection
    failed while COMMIT was in flight, after the server may already have
    made it durable. Re-submitting blindly can duplicate a business
    action - read the record first."""


class Morpholog:
    """A typed client over the ``morpholog`` CLI: arguments in, parsed
    envelope dataclasses out.

    Constructed directly without either pin it is unchecked: it runs
    whatever binary and file it is given. The generated ``open_client`` checks both once, immediately
    before the first call: a binary of another version than the package was
    generated for, or a file whose rules are not the ones it was generated
    from, is refused. That check parses the file even ahead of a call that
    needs no programme, such as ``init`` or ``migrate``. ``expected_version``
    and ``expected_model_hash`` are that same check for a client constructed
    or subclassed directly; both names are part of the pinned client surface.

    ``binary`` resolves as: explicit argument, then the
    ``MORPHOLOG_BIN`` environment variable, then ``morpholog`` on
    ``PATH``.

    ``timeout`` bounds normal single-operation calls (read, commit,
    audit, outbox) in seconds; a call that overruns raises
    ``MorphologError`` - a stuck binary becomes an operational failure,
    never a stuck request. It defaults to unbounded. ``propose_batch``
    stays unbounded even when it is set - a large import is the
    legitimate long case - and takes a per-call ``timeout`` to bound
    one batch.
    """

    def __init__(
        self,
        file: str,
        database_url: str,
        binary: str | None = None,
        timeout: float | None = None,
        expected_version: str | None = None,
        expected_model_hash: str | None = None,
    ) -> None:
        self.file = str(file)
        self.database_url = database_url
        self.binary = binary or os.environ.get("MORPHOLOG_BIN", "morpholog")
        self.timeout = timeout
        self._expected_version = expected_version
        self._expected_model_hash = expected_model_hash
        # The binary is checked once, before the first call: ``None``
        # until then, ``True`` once it agreed, or the error a mismatch
        # raised, raised again on every later call.
        self._checked: bool | MorphologError | None = None
        self._check_lock = threading.Lock()

    # ------------------------------------------------------------
    # The one subprocess seam.
    # ------------------------------------------------------------

    def _run(
        self,
        args: list[str],
        stdin: str | None = None,
        *,
        timeout: float | None,
        stdout: IO[bytes] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        """Every invocation lands here, and the compatibility check runs
        before the first of them."""
        self._ensure_compatible()
        return self._run_raw(args, stdin, timeout=timeout, stdout=stdout)

    def _ensure_compatible(self) -> envelopes.HashReport | None:
        """Refuse a binary of another version, or one serving other rules,
        before anything else runs. Asked of `hash`, whose report carries
        both, once per client, immediately before its first operation: a
        mismatch stays refused. It detects deployment skew at first use;
        it does not protect against replacing the binary or the programme
        file under a client already checked. Returns the report when this
        call ran the check."""
        if self._expected_version is None and self._expected_model_hash is None:
            return None
        with self._check_lock:
            if self._checked is True:
                return None
            if isinstance(self._checked, MorphologError):
                raise self._checked
            args = ["hash", self.file]
            proc = self._run_raw(args, None, timeout=self.timeout)
            if not proc.stdout.strip():
                raise MorphologError(
                    f"`{_redact_argv(args)}`:\n{self._redact_stderr(proc.stderr)}"
                )
            payload = json.loads(proc.stdout)
            skew = None
            if self._expected_version is not None:
                skew = envelopes.version_skew(payload, self._expected_version)
                if skew is None and envelopes.predates_versioned_hash(payload):
                    skew = (
                        f"the binary predates the versioned hash report, so it is "
                        f"older than Morpholog {self._expected_version}, which this "
                        f"client was generated for"
                    )
            if skew is not None:
                self._checked = MorphologError(
                    f"{skew} (binary `{self.binary}`; MORPHOLOG_BIN selects the "
                    f"matching one, and a client constructed directly runs unchecked)"
                )
                raise self._checked
            report = envelopes.HashReport.from_json(payload)
            if (
                self._expected_model_hash is not None
                and report.hash != self._expected_model_hash
            ):
                self._checked = MorphologError(
                    f"`{self.file}` hashes to {report.hash}; this client was generated "
                    f"from {self._expected_model_hash} - regenerate it, or point it at "
                    f"the programme it was generated from"
                )
                raise self._checked
            self._checked = True
            return report

    def _run_raw(
        self,
        args: list[str],
        stdin: str | None = None,
        *,
        timeout: float | None,
        stdout: IO[bytes] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        """The one ``subprocess.run``. A timeout is operational, not a
        decided outcome, so it raises ``MorphologError``; so is a binary
        that cannot start (missing, not executable). ``stdout``, when
        given, receives the output instead of memory."""
        try:
            return subprocess.run(
                [self.binary, *args],
                stdout=subprocess.PIPE if stdout is None else stdout,
                stderr=subprocess.PIPE,
                text=True,
                input=stdin,
                timeout=timeout,
            )
        except OSError as exc:
            raise MorphologError(
                f"`{self.binary} {_redact_argv(args)}` failed to start: {exc}"
            ) from None
        except subprocess.TimeoutExpired as exc:
            raise MorphologTimeout(
                f"`{self.binary} {_redact_argv(args)}` timed out after {timeout}s",
                stdout=_text(exc.stdout),
                stderr=self._redact_stderr(_text(exc.stderr)),
            ) from None

    def _redact_stderr(self, stderr: str) -> str:
        """Mask the client's own conninfo in any stderr it surfaces - a
        PG driver error can echo the connection string verbatim. Used at
        every raised operational error, not only ``_invoke``, so a path
        that bypasses ``_invoke`` (batch, audit) cannot leak it."""
        stderr = stderr.strip()
        if self.database_url:
            stderr = stderr.replace(self.database_url, "<redacted>")
        return stderr

    def _invoke(self, *args: str, stdin: str | None = None) -> str:
        proc = self._run(list(args), stdin=stdin, timeout=self.timeout)
        return self._decided(proc, list(args))

    def _decided(self, proc: subprocess.CompletedProcess[str], args: list[str]) -> str:
        """Stdout is the decided result, whatever the exit code; empty
        stdout is an operational failure."""
        if not proc.stdout.strip():
            raise MorphologError(f"`{_redact_argv(args)}`:\n{self._redact_stderr(proc.stderr)}")
        return proc.stdout

    def _json(self, *args: str) -> object:
        return json.loads(self._invoke(*args))

    @staticmethod
    def _report(stdout: str) -> object:
        """A deployment report, or the coded failure the binary printed in
        its place, raised."""
        payload = json.loads(stdout)
        if isinstance(payload, dict) and payload.get("status") == "error":
            refused = envelopes.PreflightError.from_json(payload)
            raise MorphologRequestError(refused.code, refused.error)
        return payload

    @staticmethod
    def _opt(flag: str, value: str | None) -> list[str]:
        return [] if value is None else [flag, value]

    @staticmethod
    def _repeat(flag: str, values: list[str] | None) -> list[str]:
        return [part for v in values or [] for part in (flag, v)]

    # ------------------------------------------------------------
    # Provisioning and model identity.
    # ------------------------------------------------------------

    def init(
        self,
        skip_if_exists: bool = False,
        least_privilege: bool = False,
        reset: bool = False,
        i_know_this_deletes_data: bool = False,
        role_prefix: str | None = None,
        root_actor: str | None = None,
        root_login: str | None = None,
        confirm: bool = False,
    ) -> envelopes.InitReport:
        """Provision the Morpholog tables.

        `reset` DESTROYS every claim, audit row and outbox entry in the
        target database, and needs `i_know_this_deletes_data` alongside
        it. Both flags are passed straight through, so the pairing is
        enforced in one place - the binary - rather than re-implemented
        here where it could drift.

        `role_prefix` names the deployment's roles `<prefix>writer` and
        `<prefix>reader`, which the report's `least_privilege` carries.
        Roles belong to the whole cluster, so a second deployment on one
        needs its own. It goes with `least_privilege`; the binary refuses
        it alone, and refuses an unlawful prefix.

        `root_actor` with `root_login` closes the deployment: every actor
        then needs a grant, and the root actor may be asserted by that
        login alone. With `skip_if_exists` it closes an existing
        deployment, whose writers must be stopped first; `confirm` closes
        it even though the audit log records actors no grant names. The
        binary checks the pairing and the login.
        """
        args = ["init", "--database-url", self.database_url]
        if skip_if_exists:
            args.append("--skip-if-exists")
        if least_privilege:
            args.append("--least-privilege")
        if reset:
            args.append("--reset")
        if i_know_this_deletes_data:
            args.append("--i-know-this-deletes-data")
        if role_prefix is not None:
            args.extend(["--role-prefix", role_prefix])
        if root_actor is not None:
            args.extend(["--root-actor", root_actor])
        if root_login is not None:
            args.extend(["--root-login", root_login])
        if confirm:
            args.append("--confirm")
        return envelopes.InitReport.from_json(self._json(*args))

    def migrate(
        self, *, check: bool = False, prepare: bool = False
    ) -> envelopes.MigrationReport:
        """Bring the database up to the schema this binary expects.

        The migrations are embedded in the binary, so an upgrade needs
        nothing fetched from a source tree. Applies whatever the database
        has not recorded, in order, and leaves a current one alone.

        **Needs a connection that owns the schema.** Under
        `--least-privilege` the runtime writer role cannot run DDL, so pass
        an administrative URL for this call rather than the one your
        proposals use. `check` only reads, and both roles are granted
        `SELECT` on the record, so a readiness probe can run as either.

        `check` reports and changes nothing. The binary exits non-zero when
        the database is not current, but this client reads stdout rather than the
        exit code, so you get the report either way - which is the more
        useful outcome, because a raise would throw away what is pending.
        Gate on the report:

            if not client.migrate(check=True).is_current:
                ...

        `prepare` does everything except the one step that pauses writers:
        the plain migrations and every preparation step of the staged one,
        which then stays pending with its `activation_preflight` reporting
        `ready`. A later plain `migrate()` completes it, in the window you
        choose. `check` and `prepare` exclude each other.
        """
        if check and prepare:
            raise ValueError("check and prepare exclude each other")
        args = ["migrate", "--database-url", self.database_url]
        if check:
            args.append("--check")
        if prepare:
            args.append("--prepare")
        return envelopes.MigrationReport.from_json(self._report(self._invoke(*args)))

    def provision_indexes(
        self,
        *,
        dry_run: bool = False,
        check: bool = False,
        prune: bool = False,
        history: bool = False,
        with_programs: list[str] | None = None,
        timeout: float | None = None,
    ) -> envelopes.ProvisionReport:
        """Reconcile the indexes and statistics this programme's proposals
        seek on. Run it on every deploy, after `migrate`.

        `with_programs` names the other `.morph` files this database
        serves. Name them all in one call: the plan is their union, a
        conflict in one applies nothing for any, and `prune` acts once,
        after every programme's requirements are recorded.

        **Needs a connection that owns the schema**, as `migrate` does.

        A conflict makes the binary exit non-zero, but this client reads
        stdout rather than the exit code, so you get the report either
        way. Gate on the report:

            report = client.provision_indexes()
            if report.has_conflict:
                ...

        `check` plans and changes nothing, as `dry_run` does; a deploy step
        gates on whether anything is outstanding:

            if not client.provision_indexes(check=True).is_current:
                ...

        `history` also builds the audit log's index that history views
        and their lookups read through, reported as `report.history`;
        with `check`, the report is current only once that index exists.

        ``timeout`` bounds this one call and defaults to unbounded,
        ignoring the client-wide timeout: an index build over a large
        table is the legitimate long case. A build cut short leaves an
        invalid index, which the next run repairs.
        """
        args = ["provision", "indexes", self.file, *(with_programs or [])]
        args.extend(["--database-url", self.database_url, "--json"])
        if dry_run:
            args.append("--dry-run")
        if check:
            args.append("--check")
        if prune:
            args.append("--prune")
        if history:
            args.append("--history")
        proc = self._run(args, timeout=timeout)
        if not proc.stdout.strip():
            raise MorphologError(f"`{_redact_argv(args)}`:\n{self._redact_stderr(proc.stderr)}")
        return envelopes.ProvisionReport.from_json(self._report(proc.stdout))

    def hash(self) -> envelopes.HashReport:
        """The stamps the binary reports for the file. When this call runs
        the pinned check, it returns the report the check read; otherwise
        it asks the binary."""
        checked = self._ensure_compatible()
        if checked is not None:
            return checked
        return envelopes.HashReport.from_json(self._json("hash", self.file))

    def check(self, strict: bool = False, *, with_database: bool = False) -> envelopes.CheckReport:
        """Check the programme. With ``with_database``, also check that it
        fits the claims this client's database holds now: a deploy step,
        not a guard on every call. A database the check cannot reach, or
        cannot serve, raises ``MorphologRequestError`` with one of
        ``envelopes.PREFLIGHT_CODES``, as ``migrate`` and
        ``provision_indexes`` do."""
        args = ["check", "--json", self.file]
        if strict:
            args.append("--strict")
        if with_database:
            args.extend(["--database-url", self.database_url])
        return envelopes.CheckReport.from_json(self._report(self._invoke(*args)))

    def guarantees(self) -> list[envelopes.Guarantee]:
        """Every invariant of this client's programme file, generated ones
        included, in the programme's order, each with the state it rules
        out. Invariants only: a gate on one transformation is not here.
        The rule text comes from this binary's formatter, so another
        version may render it differently."""
        return envelopes.parse_list(
            self._json("inspect", "guarantees", self.file, "--json"),
            envelopes.Guarantee.from_json,
        )

    def evaluate(
        self, pack: str | None = None, *, train_until: str | None = None
    ) -> envelopes.ScoreReport:
        """Replay a history the ledger admitted under this client's
        programme file's invariants, and report the transitions each would
        have refused: from ``pack``, an evidence pack read offline, or else
        from this client's database. ``train_until`` (a transition id or an
        RFC 3339 timestamp) splits the replay in two. Gates are not scored.
        A programme that cannot be scored, one using ``pre(...)`` for one,
        raises ``MorphologError``: not evaluated, which is not the same as
        refused."""
        args = ["evaluate", self.file]
        if pack is None:
            args.extend(["--database-url", self.database_url])
        else:
            args.extend(["--pack", str(pack)])
        args.extend(self._opt("--train-until", train_until))
        return envelopes.ScoreReport.from_json(self._json(*args))

    def rehearse(self, pack: str | None = None) -> envelopes.RehearsalReport:
        """Re-decide every committed proposal under this client's programme
        file, through the ordinary kernel (gates, bindings, claims and
        intents, not only invariants), each against the state the audit
        rows before it build in canonical order: from ``pack``, an evidence
        pack read offline, or else from this client's database. Reports
        the rows decided differently and refusals counted per rule. The
        record holds admitted history only, so this says what the
        programme would have refused, never what demand there was."""
        args = ["rehearse", self.file]
        if pack is None:
            args.extend(["--database-url", self.database_url])
        else:
            args.extend(["--pack", str(pack)])
        return envelopes.RehearsalReport.from_json(self._json(*args))

    # ------------------------------------------------------------
    # The commit path.
    # ------------------------------------------------------------

    def propose(
        self,
        transformation: str,
        actor: str,
        args_named: dict[str, object],
        explain_on_reject: bool = False,
    ) -> envelopes.Committed | envelopes.Rejected:
        """Propose a change by transformation name: it commits only if
        everything it touches still obeys every rule; a refusal is a lawful outcome, returned as
        ``Rejected``. When the binary says nothing was committed, it
        raises ``MorphologRequestError`` with the binary's code. Anything
        else - a commit whose outcome the runtime could not prove, a
        timeout, a crash, silence - raises ``MorphologOutcomeUnknown``:
        read the record before re-submitting."""
        args = [
            "propose", self.file, transformation,
            "--actor", actor,
            "--args-named", json.dumps({k: v for k, v in args_named.items()}),
            "--database-url", self.database_url,
        ]
        if explain_on_reject:
            args.append("--explain-on-reject")
        return self._commit(args, None, self.timeout, envelopes.parse_run_outcome)

    def submit(
        self, request: Request, actor: str, explain_on_reject: bool = False
    ) -> envelopes.Committed | envelopes.Rejected:
        """Commit a generated request model: its class names the
        transformation, its fields encode themselves."""
        return self.propose(
            request.TRANSFORMATION,
            actor,
            request.to_args_named(),
            explain_on_reject=explain_on_reject,
        )

    def propose_batch(
        self,
        rows: list[dict[str, object]],
        timeout: float | None = None,
        *,
        explain_on_reject: bool = False,
    ) -> list[envelopes.BatchReceipt]:
        """Admit many rows in one invocation (`propose --batch -`).

        Each row is a dict with ``transformation``, ``actor``, and one
        of ``args``/``args_named``. Returns one ``BatchReceipt`` per row
        when every row has one. If the binary refused the batch before
        its first row, raises ``MorphologRequestError``: nothing ran.
        If the batch ended early for any other reason - a timeout, a
        crash, a kill - raises ``MorphologBatchIncomplete`` with the
        receipts that arrived, the row that may have committed, and the
        rows that never ran. ``explain_on_reject`` attaches the
        same-snapshot why to every rejected row, as on ``propose``.
        ``timeout`` bounds this one call and defaults to unbounded,
        ignoring the client-wide timeout - a large import is the
        legitimate long-running case.
        """
        ndjson = "".join(json.dumps(row) + "\n" for row in rows)
        args = ["propose", self.file, "--batch", "-", "--database-url", self.database_url]
        if explain_on_reject:
            args.append("--explain-on-reject")
        try:
            proc = self._run(args, stdin=ndjson, timeout=timeout)
            stdout, stderr, how = proc.stdout, proc.stderr, f"exit {proc.returncode}"
            clean = proc.returncode == 0
        except MorphologTimeout as exc:
            stdout, stderr, how, clean = exc.stdout, exc.stderr, str(exc), False
        # Only whole lines count: text after the last newline is a line
        # the binary had not finished writing.
        lines = [line for line in stdout.split("\n")[:-1] if line.strip()]
        receipts: list[envelopes.BatchReceipt] = []
        # Whether a whole line could not be trusted, as opposed to the
        # output simply ending: only an ending says the rest never ran.
        untrusted = False
        for index, line in enumerate(lines):
            try:
                payload = json.loads(line)
            except ValueError:
                untrusted = True
                break
            if index == 0 and isinstance(payload, dict) and "row" not in payload:
                self._refused_before_the_first_row(payload, stderr)
            try:
                receipt = envelopes.BatchReceipt.from_json(payload)
            except envelopes.EnvelopeError:
                untrusted = True
                break
            # Receipts arrive in row order; anything else is not one.
            if receipt.row != len(receipts) + 1:
                untrusted = True
                break
            # A code this client does not know says nothing about the row.
            outcome = receipt.outcome
            if (
                isinstance(outcome, envelopes.BatchError)
                and outcome.code not in envelopes.PROPOSE_ERROR_CODES
            ):
                untrusted = True
                break
            receipts.append(receipt)
        if not rows:
            # No rows, so no receipts - but only a clean, silent exit
            # says the empty batch ran.
            if clean and not lines:
                return receipts
            raise MorphologError(
                f"an empty batch did not complete ({how}):\n{self._redact_stderr(stderr)}"
            )
        if len(receipts) == len(rows):
            return receipts
        first = len(receipts) + 1
        rest = list(range(first, len(rows) + 1))
        stopped = not clean and not untrusted
        raise MorphologBatchIncomplete(
            receipts,
            rest[:1] if stopped else rest,
            rest[1:] if stopped else [],
            f"{how}\n{self._redact_stderr(stderr)}",
        )

    def _refused_before_the_first_row(self, payload: object, stderr: str) -> None:
        """A batch refused as a whole prints one error object with no
        ``row``: nothing ran. Only a published code other than
        ``commit_outcome_unknown`` says so; anything else is left to the
        caller to read as an incomplete batch."""
        try:
            error = envelopes.RequestError.from_json(payload)
        except envelopes.EnvelopeError:
            return
        if error.code in envelopes.NOTHING_RECORDED_CODES:
            raise MorphologRequestError(
                error.code, error.error, kind=error.kind, parameter=error.parameter
            )

    def transact(
        self, acts: list[dict[str, object]], timeout: float | None = None
    ) -> envelopes.AtomicCommitted | envelopes.AtomicRejected:
        """Propose several acts as one decision (`transact --acts -`):
        every act commits or none does. Each act is a dict in the batch
        row shape; they apply in order, and each sees what the acts
        before it staged. Returns ``AtomicCommitted`` (one receipt per
        act) or ``AtomicRejected`` (the refusing act, nothing written) -
        both lawful outcomes. A known error of the whole batch raises
        ``MorphologRequestError`` with its code, whose ``retriable`` is
        true for ``serialization_failure`` and ``deadlock_detected``; a
        commit whose outcome
        the runtime could not prove, or a timeout after submission,
        raises ``MorphologOutcomeUnknown`` - read the record first,
        never re-submit blind. ``timeout`` bounds this one call and
        defaults to unbounded, as for a batch."""
        ndjson = "".join(json.dumps(act) + "\n" for act in acts)
        args = ["transact", self.file, "--acts", "-", "--database-url", self.database_url]
        return self._commit(args, ndjson, timeout, envelopes.parse_atomic_outcome)

    def submit_all(
        self, acts: Sequence[tuple[Request, str]], timeout: float | None = None
    ) -> envelopes.AtomicCommitted | envelopes.AtomicRejected:
        """``transact`` over generated request models, each with the
        actor who proposes it: every act commits or none does."""
        return self.transact(_act_rows(acts), timeout)

    def _commit(
        self,
        args: list[str],
        stdin: str | None,
        timeout: float | None,
        parse: Callable[[object], _T],
    ) -> _T:
        """Run a proposal and return its decided outcome. Only the
        binary's own statement settles it: a decided envelope, or an
        error object carrying a published code. Everything else - a
        timeout, a crash, a signal, silence, output that does not parse
        - is unknown, whatever the exit code, because the process may
        have died after COMMIT was sent."""

        def unknown(why: str, stderr: str = "") -> MorphologOutcomeUnknown:
            detail = f":\n{self._redact_stderr(stderr)}" if stderr.strip() else ""
            return MorphologOutcomeUnknown(
                f"`{_redact_argv(args)}`: {why}; the commit outcome is unknown - "
                f"read the record before re-submitting{detail}"
            )

        try:
            proc = self._run(args, stdin=stdin, timeout=timeout)
        except MorphologTimeout as exc:
            raise unknown(str(exc), exc.stderr) from None
        try:
            payload = json.loads(proc.stdout)
        except ValueError:
            raise unknown(
                f"the binary exited {proc.returncode} without a statement on stdout",
                proc.stderr,
            ) from None
        if isinstance(payload, dict) and payload.get("status") == "error":
            try:
                error = envelopes.RequestError.from_json(payload)
            except envelopes.EnvelopeError as exc:
                raise unknown(f"an error object outside the contract ({exc})") from None
            if error.code == "commit_outcome_unknown":
                raise unknown(error.error, proc.stderr)
            if error.code not in envelopes.NOTHING_RECORDED_CODES:
                raise unknown(f"an unpublished error code {error.code!r}", proc.stderr)
            raise MorphologRequestError(
                error.code, error.error, kind=error.kind, parameter=error.parameter
            )
        try:
            return parse(payload)
        except Exception as exc:
            raise unknown(f"an outcome this client does not understand ({exc})") from None

    # ------------------------------------------------------------
    # Calendar generators: rows to admit, admitting nothing themselves.
    # ------------------------------------------------------------

    def local_days(
        self,
        transformation: str,
        actor: str,
        *,
        first: str,
        until: str,
        zone: str,
        at: str | None = None,
        skipped: str | None = None,
        repeated: str | None = None,
        zoneinfo: str | None = None,
        fixed: dict[str, object] | None = None,
    ) -> list[dict[str, object]]:
        """The rows `generate local-days` prints, one per date from
        ``first`` to ``until`` inclusive (``YYYY-MM-DD``), ready for
        ``transact`` or ``propose_batch``. The binary reads the zone, the
        tzdb release and the clock changes, and decodes every row as
        ``propose`` would before printing any. ``at``, ``skipped``,
        ``repeated`` and ``zoneinfo`` are its flags of those names;
        ``fixed`` fills the transformation's other parameters, as
        ``--arg``, in the named codec's values (``to_args_named`` gives
        them): a string as written, a bool or a collection as JSON. A
        refusal raises ``MorphologError`` with the binary's
        reason, and nothing is returned."""
        return self._generate(
            [
                "generate", "local-days", self.file, transformation,
                "--actor", actor, "--from", first, "--until", until, "--zone", zone,
                *self._opt("--at", at),
                *self._opt("--skipped", skipped),
                *self._opt("--repeated", repeated),
                *self._opt("--zoneinfo", zoneinfo),
            ],
            fixed,
        )

    def business_days(
        self,
        transformation: str,
        actor: str,
        *,
        first: str,
        until: str,
        holidays: str,
        fixed: dict[str, object] | None = None,
    ) -> list[dict[str, object]]:
        """The rows `generate business-days` prints: Monday to Friday
        from ``first`` to ``until``, less the dates the holiday list at
        ``holidays`` names. As ``local_days`` otherwise."""
        return self._generate(
            [
                "generate", "business-days", self.file, transformation,
                "--actor", actor, "--from", first, "--until", until,
                "--holidays", holidays,
            ],
            fixed,
        )

    def _generate(
        self, args: list[str], fixed: dict[str, object] | None
    ) -> list[dict[str, object]]:
        pairs = [
            f"{name}={value if isinstance(value, str) else json.dumps(value)}"
            for name, value in (fixed or {}).items()
        ]
        args += self._repeat("--arg", pairs)
        proc = self._run(args, timeout=self.timeout)
        if proc.returncode != 0:
            raise MorphologError(f"`{_redact_argv(args)}`:\n{self._redact_stderr(proc.stderr)}")
        return [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]

    def explain(
        self, transformation: str, actor: str, args_named: dict[str, object]
    ) -> envelopes.Explanation:
        return envelopes.Explanation.from_json(
            self._json(
                "explain", self.file, transformation,
                "--actor", actor,
                "--args-named", json.dumps(args_named),
                "--json",
                "--database-url", self.database_url,
            )
        )

    def explain_acts(self, acts: list[dict[str, object]]) -> envelopes.ExplainedActs:
        """``transact``'s acts explained as one decision (``explain
        --acts -``): each act against the state the acts before it would
        leave, all at one decision time, ending at the first that is not
        admissible. Nothing is recorded. It is the kernel's verdict over
        the sequence, not a promise that ``transact`` commits."""
        ndjson = "".join(json.dumps(act) + "\n" for act in acts)
        args = ["explain", self.file, "--acts", "-", "--json", "--database-url", self.database_url]
        proc = self._run(args, stdin=ndjson, timeout=self.timeout)
        payload = json.loads(self._decided(proc, args))
        return envelopes.ExplainedActs.answering(payload, len(acts))

    # ------------------------------------------------------------
    # Reading governed state back.
    # ------------------------------------------------------------

    def claims(self, *predicates: str, as_of: str | None = None) -> list[envelopes.ClaimRead]:
        """The bare read: the claims table is the authority, an unknown
        predicate matches nothing. Tagged args decoded to bare values.
        Each claim names the transition that made it present.

        `as_of` reads the claims as they were at a past moment - a
        transition id, or an RFC 3339 timestamp resolved to the last
        transition placed in the audit order at or before it.
        """
        return self._claims(predicates, envelopes.ClaimRead.from_json, named=False, as_of=as_of)

    def claims_named(
        self,
        *predicates: str,
        as_of: str | None = None,
        where: dict[str, str] | None = None,
    ) -> list[envelopes.NamedClaimRead]:
        """The named read: the programme is the authority, skew is a
        hard error on the binary side. Values stay wire-true; the
        generated read models parse them by declared kind. `as_of` and
        `asserted_in` as on ``claims``.

        `where` narrows by argument value - ``where={"invoice_id": "inv_1"}``
        - so rows that cannot match are never transferred or decoded.
        That is what it saves: the database still scans the predicate,
        because no index covers argument positions.
        Field names resolve against the programme, so exactly one
        predicate must be named and an undeclared field is an error, not
        an empty list. Filtering runs in the database except under
        `as_of`, where the state is replayed first.
        """
        return self._claims(
            predicates, envelopes.NamedClaimRead.from_json, named=True, as_of=as_of, where=where
        )

    def _claims(
        self,
        predicates: tuple[str, ...],
        parse: Callable[[object], _T],
        named: bool,
        as_of: str | None,
        where: dict[str, str] | None = None,
    ) -> list[_T]:
        argv = ["inspect", "claims"]
        argv += self._repeat("--predicate", list(predicates))
        argv += self._opt("--as-of", as_of)
        argv += self._repeat("--where", [f"{k}={v}" for k, v in (where or {}).items()])
        if named:
            argv += ["--named", self.file]
        payload = self._json(*argv, "--database-url", self.database_url)
        return envelopes.parse_list(payload, parse)

    def rejections(
        self, *, limit: int = 100, mentions: str | None = None
    ) -> list[envelopes.RejectionRow]:
        """The most recent refusals, newest first, with the values the refused
        rule was reading where the kernel could pin them.

        Bounded: the log grows with every refusal, so raise `limit` to reach
        further back rather than expecting the whole history. A witness runs
        to a few hundred bytes, so a large limit is a large response.

        **An operational floor, not a ledger.** Writes are at-most-once and
        happen after rollback, so a storm or an insert failure can leave a
        refusal unrecorded; audit remains the only legitimacy-grade record.
        Read a row as a lead to follow, and never as proof of what did or
        did not happen.

        ``mentions`` keeps only the refusals naming that subject in their
        arguments, witness or compared values; ``limit`` then counts those.
        """
        payload = self._json(
            "inspect",
            "rejections",
            *self._mentions(mentions),
            "--limit",
            str(limit),
            "--database-url",
            self.database_url,
        )
        return envelopes.parse_list(payload, envelopes.RejectionRow.from_json)

    def derived(self, name: str, *, as_of: str | None = None) -> list[envelopes.ClaimInstance]:
        """Compute a read-side view (a derived claim) directly from the
        admitted claims - the authoritative, always-live read; it never
        consults the ``refresh_derived`` cache. Rows are tagged
        ``ClaimInstance``s, the same shape ``claims`` returns.

        `as_of` computes the view over the state as it was at a past
        moment - a transition id, or an RFC 3339 timestamp resolved to
        the last transition placed in the audit order at or before it.
        Diffing the same
        view at two coordinates is the correction blast-radius read.
        """
        return self._derived(name, envelopes.ClaimInstance.from_json, named=False, as_of=as_of)

    def derived_named(
        self, name: str, *, as_of: str | None = None, where: dict[str, str] | None = None
    ) -> list[envelopes.NamedClaim]:
        """``derived`` with each row's arguments decoded by declared
        field name (the generated read models parse them by declared
        kind). Same authority and skew contract as ``claims_named``.

        `where` narrows by field, as on ``claims_named``. A derived view
        is computed from claims, so this narrows the answer rather than
        the work - unlike the claims read, which pushes the comparison
        into the database.
        """
        return self._derived(
            name, envelopes.NamedClaim.from_json, named=True, as_of=as_of, where=where
        )

    def _derived(
        self,
        name: str,
        parse: Callable[[object], _T],
        named: bool,
        as_of: str | None,
        where: dict[str, str] | None = None,
    ) -> list[_T]:
        argv = ["inspect", "derived", self.file, name]
        if named:
            argv.append("--named")
        argv += self._opt("--as-of", as_of)
        argv += self._repeat("--where", [f"{k}={v}" for k, v in (where or {}).items()])
        payload = self._json(*argv, "--database-url", self.database_url)
        return envelopes.parse_list(payload, parse)

    def audit(
        self,
        after: str | None = None,
        *,
        mentions: str | None = None,
    ) -> list[envelopes.AuditRow]:
        """The audit tail: committed transitions in the log's canonical
        order, one ``AuditRow`` per NDJSON line. ``after`` resumes
        strictly after a previously seen transition id - lossless: rows
        at or after the order of a writer still in flight are withheld
        until the next call, never skipped. An empty tail is a lawful
        empty list.

        ``mentions`` keeps only the transitions naming that subject in
        their arguments, claims or intents. ``after`` and the watermark
        apply as without it, so a filtered tail withholds and resumes
        exactly as the whole one; a sparse subject means the binary
        walks the tail to find it, and an empty result moves no cursor."""
        return [
            envelopes.AuditRow.from_json(row)
            for row in self._audit_lines(after, named=False, mentions=mentions)
        ]

    def audit_named(
        self,
        after: str | None = None,
        *,
        mentions: str | None = None,
    ) -> list[envelopes.AuditRowNamed]:
        """The audit tail with asserted/retracted claims decoded by
        declared field name under this programme's authority (skew is
        a hard error on the binary side). ``arguments`` and intent
        payloads stay positional - a different vocabulary.
        ``mentions`` as on ``audit``."""
        return [
            envelopes.AuditRowNamed.from_json(row)
            for row in self._audit_lines(after, named=True, mentions=mentions)
        ]

    @staticmethod
    def _mentions(subject: str | None) -> list[str]:
        if subject is None:
            return []
        if subject == "":
            raise ValueError("mentions needs a subject; an empty one names nothing")
        return ["--mentions", subject]

    def _audit_lines(
        self,
        after: str | None,
        named: bool,
        mentions: str | None = None,
    ) -> list[dict[str, object]]:
        # Not _invoke: an empty tail is a lawful empty stdout, not a
        # protocol violation - so the discrimination here is on the
        # exit code alone.
        argv = ["inspect", "audit"]
        if after is not None:
            argv.extend(["--after", after])
        if named:
            argv.extend(["--named", self.file])
        argv += self._mentions(mentions)
        argv.extend(["--database-url", self.database_url])
        proc = self._run(argv, timeout=self.timeout)
        if proc.returncode != 0:
            raise MorphologError(
                f"inspect audit failed (exit {proc.returncode}):\n"
                f"{self._redact_stderr(proc.stderr)}"
            )
        return [
            json.loads(line) for line in proc.stdout.splitlines() if line.strip()
        ]

    def coverage(self) -> envelopes.CoverageReport:
        """Replay the audit log and report which rules have ever
        actually done work - per invariant, whether its condition ever
        matched anything and whether it ever refused a real proposal
        (the `constrained` verdict, counted from the operational
        rejection log); per transformation, whether it was ever used
        and how often it was refused. Read-only."""
        return envelopes.CoverageReport.from_json(
            self._json(
                "inspect", "coverage", self.file,
                "--json",
                "--database-url", self.database_url,
            )
        )

    def refresh_derived(self) -> envelopes.RefreshDerivedReport:
        """Recompute every derived claim with the kernel and publish a
        new generation of the ``morpholog_read`` cache that the
        generated derived SQL views read. Operational, out of band:
        run it after an import or on a schedule. It feeds only the SQL
        views - the ``derived`` reads above compute live and never
        need it."""
        return envelopes.RefreshDerivedReport.from_json(
            self._json(
                "refresh", "derived", self.file,
                "--database-url", self.database_url,
            )
        )

    def refresh_snapshots(self, every: int | None = None) -> envelopes.RefreshSnapshotsReport:
        """Keep the admitted state after every ``every`` rows of the
        audit log (the binary's default when omitted), so an as-of read
        replays only the rows after the nearest one. A disposable cache:
        builds what is missing, deletes what is off that grid, and no
        verifier reads it. Run it on a schedule."""
        return envelopes.RefreshSnapshotsReport.from_json(
            self._json(
                "refresh", "snapshots",
                "--database-url", self.database_url,
                *self._opt("--every", None if every is None else str(every)),
            )
        )

    # ------------------------------------------------------------
    # Tamper-evidence: replay, checkpoints, evidence packs.
    # ------------------------------------------------------------

    def audit_verify(
        self,
        anchor_file: str | None = None,
        require_signatures: bool = False,
        views_schema: str | None = None,
        *,
        require_signatures_from: int | None = None,
        require_signing_key: str | None = None,
        trusted_tsa_file: str | None = None,
    ) -> envelopes.VerifyReport:
        """Replay the audit log against the claims table and check the
        audit Merkle tree against its checkpoints (and an external
        ``anchor_file`` if given). ``require_signatures`` is compliance
        mode: an unsigned checkpoint becomes a failing verdict;
        ``require_signatures_from`` asks only of checkpoints at or after
        that tree size, and ``require_signing_key`` (a file holding the
        ``ed25519-pub:<hex>`` key) fails a covered checkpoint with no
        signature by that key, on top of the key being authorised in
        the log, never instead of it. ``views_schema`` also verifies the generated SQL view surface
        in that schema against its recorded seals, adding the ``views``
        verdict to the report. ``trusted_tsa_file`` (a PEM file of
        timestamp-authority CA certificates) is what the checkpoints'
        external witnesses are judged against; without it a sound
        witness reports ``unverified``. A divergence, tamper, or invalid
        witness is a decided verdict on stdout, not an operational
        error."""
        args = ["audit", "verify", "--database-url", self.database_url]
        if anchor_file is not None:
            args.extend(["--anchor-file", str(anchor_file)])
        args.extend(
            self._signature_policy_args(
                require_signatures, require_signatures_from, require_signing_key
            )
        )
        if views_schema is not None:
            args.extend(["--views-schema", views_schema])
        if trusted_tsa_file is not None:
            args.extend(["--trusted-tsa-file", str(trusted_tsa_file)])
        return envelopes.VerifyReport.from_json(self._json(*args))

    def inspect_checkpoints(
        self, *, trusted_tsa_file: str | None = None
    ) -> envelopes.CheckpointsRead:
        """The head, every checkpoint as stored, and their witnesses judged
        against ``trusted_tsa_file`` as ``audit_verify`` judges them,
        without replaying the log. The head is the stable prefix a
        checkpoint taken now would cover, and the rows committed past it.
        A verified witness says its checkpoint existed by then; only
        ``audit_verify`` proves the log still agrees."""
        args = ["inspect", "checkpoints", "--database-url", self.database_url]
        if trusted_tsa_file is not None:
            args.extend(["--trusted-tsa-file", str(trusted_tsa_file)])
        return envelopes.CheckpointsRead.from_json(self._json(*args))

    def audit_checkpoint(
        self,
        signing_key: str | None = None,
        key_id: str | None = None,
        *,
        witnesses: list[str] | None = None,
        covering: str | None = None,
        wait: float | None = None,
    ) -> envelopes.CheckpointCreated | envelopes.CheckpointNoNewRows:
        """Record a checkpoint over the current stable prefix, or return
        the unchanged head - either way a usable external anchor. Pass
        ``signing_key`` (a PKCS#8 PEM path) and ``key_id`` to sign the new
        tree head, so the anchor is attributable. The checkpoint's stable
        prefix rests on the same resume horizon as ``audit``.
        ``witnesses`` (each ``"rfc3161:<url>"``) has those
        timestamp authorities countersign the new head after the commit;
        the checkpoint is recorded either way, and a failed submission
        raises ``MorphologWitnessFailed`` carrying the head as stored, to
        retry with ``audit_witness``. With
        ``covering`` (a transition id) the result's head contains that
        transition, or the call raises: ``MorphologNotCovered`` while it
        is outside the stable prefix (nothing recorded; retry after the
        prefix advances), ``MorphologError`` for an id the log does not
        hold. ``wait`` (seconds, with ``covering``) has the command ask
        again while the transition is withheld, up to that long, before
        raising ``MorphologNotCovered``; any other error raises at once."""
        if (signing_key is None) != (key_id is None):
            raise ValueError("signing_key and key_id must be given together")
        if wait is not None and (covering is None or wait < 0):
            raise ValueError("wait needs covering, and cannot be negative")
        args = ["audit", "checkpoint", "--database-url", self.database_url]
        if signing_key is not None:
            args.extend(["--signing-key", str(signing_key), "--key-id", str(key_id)])
        args += self._repeat("--witness", witnesses)
        args += self._opt("--covering", covering)
        args += self._opt("--wait", None if wait is None else f"{wait}s")
        timeout = self.timeout
        if timeout is not None and wait is not None:
            timeout += wait
        proc = self._run(args, timeout=timeout)
        payload = json.loads(self._decided(proc, args))
        if isinstance(payload, dict) and payload.get("status") == "error":
            raise MorphologNotCovered(envelopes.CheckpointRefusal.from_json(payload))
        outcome = envelopes.parse_checkpoint_outcome(payload)
        if witnesses and proc.returncode != 0:
            raise MorphologWitnessFailed(outcome.checkpoint, self._redact_stderr(proc.stderr))
        return outcome

    def audit_witness(self, tree_size: int, witnesses: list[str]) -> envelopes.Checkpoint:
        """Have timestamp authorities (each ``"rfc3161:<url>"``) witness
        the checkpoint recorded at ``tree_size``, storing each exact
        response on it as it arrives. Returns the checkpoint as now
        stored. Every authority is attempted; a response that is not over
        this head is refused and stores nothing, and if any authority
        failed the call raises ``MorphologWitnessFailed`` carrying the
        checkpoint with the others' witnesses already stored."""
        if not witnesses:
            raise ValueError("name at least one witness")
        args = ["audit", "witness", "--database-url", self.database_url]
        args.extend(["--tree-size", str(tree_size)])
        args += self._repeat("--witness", witnesses)
        proc = self._run(args, timeout=self.timeout)
        checkpoint = envelopes.Checkpoint.from_json(json.loads(self._decided(proc, args)))
        if proc.returncode != 0:
            raise MorphologWitnessFailed(checkpoint, self._redact_stderr(proc.stderr))
        return checkpoint

    def audit_export(
        self, path: str, tree_size: int | None = None, timeout: float | None = None
    ) -> envelopes.PrefixPackManifest:
        """Write a complete-prefix evidence pack covering the latest
        checkpoint, or the one at ``tree_size``, to ``path``, and return its
        manifest. The pack goes to a file beside ``path`` and replaces
        ``path`` only once the export has succeeded, so a failed export
        leaves no partial pack. It carries the full audit prefix -
        confidential data, not selective disclosure. It compresses well
        with gzip, and ``audit_verify_pack`` reads it either way.
        ``timeout`` bounds this one call and defaults to unbounded: a long
        history is the legitimate long-running case."""
        args = ["audit", "export", "--database-url", self.database_url]
        if tree_size is not None:
            args.extend(["--tree-size", str(tree_size)])
        directory = os.path.dirname(os.path.abspath(path))
        fd, partial = tempfile.mkstemp(dir=directory, prefix=".morpholog-export-")
        try:
            with os.fdopen(fd, "wb") as out:
                proc = self._run(args, timeout=timeout, stdout=out)
            if proc.returncode != 0:
                raise MorphologError(
                    f"`{_redact_argv(args)}`:\n{self._redact_stderr(proc.stderr)}"
                )
            with open(partial, "rb") as written:
                manifest = envelopes.PrefixPackManifest.from_json(json.loads(written.readline()))
            os.replace(partial, path)
            return manifest
        except BaseException:
            with contextlib.suppress(FileNotFoundError):
                os.unlink(partial)
            raise

    def audit_verify_pack(
        self,
        pack_file: str,
        anchor_file: str | None = None,
        require_signatures: bool = False,
        *,
        require_signatures_from: int | None = None,
        require_signing_key: str | None = None,
        witnesses: bool = False,
        trusted_tsa_file: str | None = None,
    ) -> envelopes.PackVerificationReport[envelopes.TreeVerification]:
        """Verify a prefix evidence pack offline - no database. Returns the
        tamper-evidence verdict; a tamper or malformed pack is a decided
        verdict on stdout. ``require_signatures``, ``require_signatures_from``
        and ``require_signing_key`` are the verifier's policy, as on
        ``audit_verify``; the pin needs a complete-prefix pack, and a
        window or selective pack refuses it as an operational error. The
        result is a ``PackVerificationReport``: this verdict, the login
        roles seen under a new OID among the pack's rows, and, with
        ``witnesses=True`` or a ``trusted_tsa_file``, what the pack's
        external witnesses prove."""
        return self._verify_pack(
            envelopes.parse_tree_verification,
            pack_file,
            anchor_file,
            require_signatures,
            require_signatures_from,
            require_signing_key,
            witnesses,
            trusted_tsa_file,
        )

    def audit_export_window(
        self,
        from_tree_size: int | None = None,
        to_tree_size: int | None = None,
        from_anchor: str | None = None,
    ) -> envelopes.WindowEvidencePack:
        """Export a WINDOW pack between an earlier checkpoint and the
        covering one (latest, or ``to_tree_size``): it proves the covered
        range extends that start. Give the start as ``from_anchor`` (a path
        to the prior period's checkpoint file - the trust object, and export
        refuses if the stored start has diverged from it) or the weaker
        ``from_tree_size``; exactly one. Carries the window's rows -
        confidential data, not selective disclosure."""
        if (from_anchor is None) == (from_tree_size is None):
            raise ValueError("give exactly one of from_anchor or from_tree_size")
        args = ["audit", "export", "--database-url", self.database_url]
        if from_anchor is not None:
            args.extend(["--from-anchor", str(from_anchor)])
        else:
            args.extend(["--from-tree-size", str(from_tree_size)])
        if to_tree_size is not None:
            args.extend(["--tree-size", str(to_tree_size)])
        return envelopes.WindowEvidencePack.from_json(self._json(*args))

    def audit_verify_pack_window(
        self,
        pack_file: str,
        anchor_file: str | None = None,
        require_signatures: bool = False,
        *,
        require_signatures_from: int | None = None,
        require_signing_key: str | None = None,
        witnesses: bool = False,
        trusted_tsa_file: str | None = None,
    ) -> envelopes.PackVerificationReport[envelopes.WindowVerification]:
        """Verify a window pack offline - no database. Returns the window
        verdict; a tamper, inconsistent extension, or malformed pack is a
        decided verdict on stdout. ``require_signatures`` is compliance
        mode, as on ``audit_verify_pack``. The
        result is a ``PackVerificationReport``: this verdict, the login
        roles seen under a new OID among the pack's rows, and, with
        ``witnesses=True`` or a ``trusted_tsa_file``, what the pack's
        external witnesses prove."""
        return self._verify_pack(
            envelopes.parse_window_verification,
            pack_file,
            anchor_file,
            require_signatures,
            require_signatures_from,
            require_signing_key,
            witnesses,
            trusted_tsa_file,
        )

    def audit_export_selective(
        self,
        transitions: list[str],
        tree_size: int | None = None,
    ) -> envelopes.SelectiveEvidencePack:
        """Export a SELECTIVE pack disclosing only the named transitions,
        each proven included at its position under the covering checkpoint
        (latest, or ``tree_size``). Undisclosed rows are absent entirely.
        The pack proves the disclosed rows authentic - it does NOT prove
        the selection complete, and disclosed positions and count are
        themselves visible."""
        if not transitions:
            raise ValueError("a selective pack must disclose at least one transition")
        args = ["audit", "export", "--database-url", self.database_url]
        for transition in transitions:
            args.extend(["--transition", str(transition)])
        if tree_size is not None:
            args.extend(["--tree-size", str(tree_size)])
        return envelopes.SelectiveEvidencePack.from_json(self._json(*args))

    def audit_verify_pack_selective(
        self,
        pack_file: str,
        anchor_file: str | None = None,
        require_signatures: bool = False,
        *,
        require_signatures_from: int | None = None,
        require_signing_key: str | None = None,
        witnesses: bool = False,
        trusted_tsa_file: str | None = None,
    ) -> envelopes.PackVerificationReport[envelopes.SelectiveVerification]:
        """Verify a selective pack offline - no database. Returns the
        selective verdict; a row not included, anchor mismatch, or
        malformed pack is a decided verdict on stdout.
        ``require_signatures`` is compliance mode, as on
        ``audit_verify_pack``. The
        result is a ``PackVerificationReport``: this verdict, the login
        roles seen under a new OID among the pack's rows, and, with
        ``witnesses=True`` or a ``trusted_tsa_file``, what the pack's
        external witnesses prove."""
        return self._verify_pack(
            envelopes.parse_selective_verification,
            pack_file,
            anchor_file,
            require_signatures,
            require_signatures_from,
            require_signing_key,
            witnesses,
            trusted_tsa_file,
        )

    @staticmethod
    def _signature_policy_args(
        require_signatures: bool,
        require_signatures_from: int | None,
        require_signing_key: str | None,
    ) -> list[str]:
        args: list[str] = []
        if require_signatures:
            args.append("--require-signatures")
        if require_signatures_from is not None:
            args.extend(["--require-signatures-from", str(require_signatures_from)])
        if require_signing_key is not None:
            args.extend(["--require-signing-key", str(require_signing_key)])
        return args

    def audit_receipt(
        self, derived: str, pack_file: str, path: str
    ) -> envelopes.EvaluationReceipt:
        """State what the derived read ``derived`` gives under this
        client's programme over a complete-prefix pack, as a receipt
        written to ``path`` - offline, no database. The file holds the
        binary's output byte for byte and is written only once a receipt
        was issued. A pack that does not verify as intact or is not a
        complete prefix, or a read the programme does not derive, is an
        operational error."""
        text = self._invoke(
            "audit", "receipt", self.file, "--pack", str(pack_file), "--derived", derived
        )
        receipt = envelopes.EvaluationReceipt.from_json(json.loads(text))
        with open(path, "w", encoding="utf-8") as out:
            out.write(text)
        return receipt

    def audit_verify_receipt(
        self,
        receipt_file: str,
        pack_file: str,
        anchor_file: str | None = None,
        require_signatures: bool = False,
        *,
        require_signatures_from: int | None = None,
        require_signing_key: str | None = None,
        witnesses: bool = False,
        trusted_tsa_file: str | None = None,
    ) -> envelopes.ReceiptVerificationReport:
        """Check a receipt offline by recomputing it under this client's
        programme over a complete-prefix pack covering exactly the
        receipt's checkpoint. The pack is verified as by
        ``audit_verify_pack``, with the same trust arguments; a refused
        receipt is a decided report, layer by layer, not an exception. It
        proves the receipt's statement follows from that history and
        programme, not that the receipt is the one originally issued."""
        args = [
            "audit",
            "verify-receipt",
            self.file,
            "--receipt",
            str(receipt_file),
            "--pack",
            str(pack_file),
        ]
        args += self._pack_trust_args(
            anchor_file,
            require_signatures,
            require_signatures_from,
            require_signing_key,
            witnesses,
            trusted_tsa_file,
        )
        return envelopes.ReceiptVerificationReport.from_json(self._json(*args))

    def _verify_pack(
        self,
        parse_verdict: Callable[[object], _Verdict],
        pack_file: str,
        anchor_file: str | None,
        require_signatures: bool,
        require_signatures_from: int | None,
        require_signing_key: str | None,
        witnesses: bool,
        trusted_tsa_file: str | None,
    ) -> envelopes.PackVerificationReport[_Verdict]:
        args = ["audit", "verify-pack", str(pack_file)]
        args += self._pack_trust_args(
            anchor_file,
            require_signatures,
            require_signatures_from,
            require_signing_key,
            witnesses,
            trusted_tsa_file,
        )
        return envelopes.PackVerificationReport.from_json(self._json(*args), parse_verdict)

    def _pack_trust_args(
        self,
        anchor_file: str | None,
        require_signatures: bool,
        require_signatures_from: int | None,
        require_signing_key: str | None,
        witnesses: bool,
        trusted_tsa_file: str | None,
    ) -> list[str]:
        args = []
        if anchor_file is not None:
            args.extend(["--anchor-file", str(anchor_file)])
        args.extend(
            self._signature_policy_args(
                require_signatures, require_signatures_from, require_signing_key
            )
        )
        if witnesses:
            args.append("--witnesses")
        if trusted_tsa_file is not None:
            args.extend(["--trusted-tsa-file", str(trusted_tsa_file)])
        return args

    # ------------------------------------------------------------
    # The outbox lease protocol.
    # ------------------------------------------------------------

    def outbox_claim(
        self,
        intent_type: str,
        lease_seconds: int | None = None,
        worker_id: str | None = None,
    ) -> envelopes.OutboxRow | None:
        args = [
            "outbox", "claim",
            "--intent-type", intent_type,
            "--database-url", self.database_url,
        ]
        if lease_seconds is not None:
            args.extend(["--lease-seconds", str(lease_seconds)])
        if worker_id is not None:
            args.extend(["--worker-id", worker_id])
        return envelopes.parse_outbox_claim(self._json(*args))

    def outbox_complete(
        self,
        intent_id: str,
        worker_id: str,
        outcome: str = "delivered",
        retry_after_seconds: int | None = None,
        reason: str | None = None,
    ) -> envelopes.OutboxUpdate:
        args = [
            "outbox", "complete", intent_id,
            "--worker-id", worker_id,
            "--outcome", outcome,
            "--database-url", self.database_url,
        ]
        if retry_after_seconds is not None:
            args.extend(["--retry-after-seconds", str(retry_after_seconds)])
        if reason is not None:
            args.extend(["--reason", reason])
        return envelopes.OutboxUpdate.from_json(self._json(*args))

    def outbox_release(self, intent_id: str, worker_id: str) -> envelopes.OutboxUpdate:
        return envelopes.OutboxUpdate.from_json(
            self._json(
                "outbox", "release", intent_id,
                "--worker-id", worker_id,
                "--database-url", self.database_url,
            )
        )
