"""A resident ``morpholog session`` process: one child, one warm
database connection, many operations - the escape from the per-call
subprocess and connection tax. ``Session.connect`` speaks the same wire
to one connection on a ``morpholog serve`` socket instead, where the
service has chosen the programme and holds the database login.

The wire is lockstep NDJSON: one request line in, one response line
out, in order, with no correlation ids - so this client serialises
callers with a lock rather than documenting "not thread-safe", and
treats any break in the lockstep as fatal to the whole session. That
is the load-bearing lifecycle rule: after a timeout, a dead process,
or a malformed response, a late line could otherwise be consumed as
the answer to the NEXT request, silently desynchronising every
outcome that follows. The session is POISONED instead: the child is
terminated and every subsequent call refuses.

The second load-bearing rule is what a lost response means. Once a
propose request has been written and flushed, no trustworthy response
means the commit outcome is UNKNOWN - the database may have committed
before the failure. That case raises ``MorphologOutcomeUnknown``,
never plain ``MorphologError``: blindly re-submitting can duplicate a
business action. A ``serialization_failure`` or ``deadlock_detected``
error receipt, by contrast, is safe to re-submit on - the request was
decided as not-committed.

The connection string travels in the child's environment, never its
argv: a resident process would otherwise show it in the OS process
list for its whole lifetime.
"""

from __future__ import annotations

import collections
import functools
import json
import os
import queue
import socket
import subprocess
import threading
import time
from typing import Callable, Sequence, TypeVar

from . import envelopes
from .adapter import (
    MorphologError,
    MorphologOutcomeUnknown,
    MorphologRequestError,
    Request,
    _act_rows,
    _redact_argv,
)

_T = TypeVar("_T")

#: The wire version this client speaks; the ready line must agree.
PROTOCOL = 1

#: How many trailing stderr lines are kept for error messages.
_STDERR_TAIL = 50

#: The whole reaping sequence - graceful exit, terminate, kill, drain
#: joins - shares this many seconds. Staged under one deadline so a
#: child that ignores every signal cannot stack one wait on the next.
_SHUTDOWN_BUDGET = 5.0

#: The name of a socket connection's reader thread.
_READER = "morpholog-serve-reader"


class _ResponseContract(Exception):
    """A response that broke its pinned shape, raised by a decoder
    while the exchange lock is still held. The exchange poisons the
    session and re-raises it as the caller's error, so no decision
    about a response is ever made after the lock has been released."""

    def __init__(self, poison: str, detail: str) -> None:
        super().__init__(detail)
        self.poison = poison
        self.detail = detail


def _decode_atomic(
    payload: object, expected_row: int
) -> envelopes.AtomicCommitted | envelopes.AtomicRejected:
    """The transact decoder: the one atomic outcome, matched to the row
    THIS caller sent (the session adds it beside the outcome)."""
    if not isinstance(payload, dict) or payload.get("row") != expected_row:
        raise _ResponseContract(
            "a transact response did not match the request row",
            f"session answered row {payload.get('row') if isinstance(payload, dict) else None} "
            f"to request {expected_row}",
        )
    try:
        return envelopes.parse_atomic_outcome(payload)
    except envelopes.EnvelopeError as exc:
        raise _ResponseContract(
            "a transact response did not match the outcome contract",
            f"unparseable transact outcome: {exc}",
        ) from None


def _decode_receipt(
    payload: object, expected_row: int, asked: int | None = None
) -> envelopes.Committed | envelopes.Rejected:
    """The propose decoder: parse the receipt, match it to the row
    THIS caller sent, and refuse an error receipt where an outcome
    belongs (errors answer through the session's own path). Every check reads
    the local expected row - never the session's shared counter,
    which a concurrent caller may already have advanced."""
    try:
        receipt = envelopes.BatchReceipt.from_json(payload)
    except envelopes.EnvelopeError as exc:
        raise _ResponseContract(
            "a propose response did not match the receipt contract",
            f"unparseable propose receipt: {exc}",
        ) from None
    if receipt.row != expected_row:
        raise _ResponseContract(
            "response row does not match the request",
            f"session answered row {receipt.row} to request {expected_row}",
        )
    if isinstance(receipt.outcome, envelopes.BatchError):
        raise _ResponseContract(
            "a propose response carried an error receipt where an outcome belongs",
            f"error receipt in an outcome position ({receipt.outcome.code}): "
            f"{receipt.outcome.error}",
        )
    if isinstance(receipt.outcome, envelopes.Committed):
        returned = receipt.outcome.returned
        if (None if returned is None else len(returned)) != asked:
            raise _ResponseContract(
                "a commit did not answer the rows it was asked for",
                f"asked for {asked} derived claims, got {returned!r}",
            )
    return receipt.outcome


def _decode_explanation(payload: object, expected_row: int) -> envelopes.Explanation:
    """The explain decoder: the one-shot explanation, matched to the row
    THIS caller sent. A kernel error is a verdict inside it, never a
    broken exchange."""
    if not isinstance(payload, dict) or payload.get("row") != expected_row:
        raise _ResponseContract(
            "an explain response did not match the request row",
            f"session answered row {payload.get('row') if isinstance(payload, dict) else None} "
            f"to request {expected_row}",
        )
    try:
        return envelopes.Explanation.from_json(payload)
    except envelopes.EnvelopeError as exc:
        raise _ResponseContract(
            "an explain response did not match the explanation contract",
            f"unparseable explanation: {exc}",
        ) from None


def _decode_explained_acts(
    payload: object, expected_row: int, *, requested: int
) -> envelopes.ExplainedActs:
    """The explain_acts decoder: the explanations, matched to the row
    THIS caller sent and to the number of acts it sent."""
    if not isinstance(payload, dict) or payload.get("row") != expected_row:
        raise _ResponseContract(
            "an explain_acts response did not match the request row",
            f"session answered row {payload.get('row') if isinstance(payload, dict) else None} "
            f"to request {expected_row}",
        )
    try:
        return envelopes.ExplainedActs.answering(payload, requested)
    except envelopes.EnvelopeError as exc:
        raise _ResponseContract(
            "an explain_acts response did not match the explained_acts contract",
            f"unparseable explanations: {exc}",
        ) from None


def _decode_rows(parse: Callable[[object], _T]) -> Callable[[object, int], list[_T]]:
    """The read decoder: the pinned array shape, then every row
    against its envelope contract."""

    def decode(payload: object, _expected_row: int) -> list[_T]:
        if not isinstance(payload, list):
            raise _ResponseContract(
                "a read response was not the pinned array shape",
                f"malformed read response: {payload!r}",
            )
        try:
            return [parse(r) for r in payload]
        except envelopes.EnvelopeError as exc:
            raise _ResponseContract(
                "a read row did not match the pinned contract",
                f"malformed read row: {exc}",
            ) from None

    return decode


def _subject(mentions: str | None) -> str | None:
    """A ``mentions`` filter, refused when empty, as on the one-shot client."""
    if mentions == "":
        raise ValueError("mentions needs a subject; an empty one names nothing")
    return mentions


class _Child:
    """The transport to a ``morpholog session`` child: its stdin, its
    stdout drained into the response queue, and its stderr kept as a
    bounded tail for error messages."""

    def __init__(self, binary: str, file: str, database_url: str) -> None:
        self.binary = binary
        self._database_url = database_url
        argv = [binary, "session", file]
        env = dict(os.environ)
        env["DATABASE_URL"] = database_url
        try:
            self.process = subprocess.Popen(
                argv,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                encoding="utf-8",
                errors="strict",
                env=env,
            )
        except OSError as exc:
            raise MorphologError(f"`{_redact_argv(argv)}` failed to start: {exc}") from None

        # Both pipes are drained by threads: stdout into the response
        # queue the session waits on, stderr into a bounded tail - an
        # unread stderr pipe could otherwise fill and deadlock the
        # child. ``None`` in the queue means the child closed stdout.
        self.responses: queue.Queue[str | None] = queue.Queue()
        self._stderr_tail: collections.deque[str] = collections.deque(maxlen=_STDERR_TAIL)
        # The tail is written by the drain thread and read by error
        # paths that already hold the operation lock, so the ordering
        # is always operation lock then stderr lock, never the reverse.
        self._stderr_lock = threading.Lock()
        self._drains = [
            threading.Thread(target=self._drain_stdout, daemon=True),
            threading.Thread(target=self._drain_stderr, daemon=True),
        ]
        for thread in self._drains:
            thread.start()

    def write(self, line: str) -> None:
        stdin = self.process.stdin
        assert stdin is not None
        stdin.write(line + "\n")
        stdin.flush()

    def ended(self) -> str:
        return f"the session process ended unexpectedly:\n{self.diagnostic()}"

    def write_failed(self, exc: Exception) -> str:
        return self.ended()

    def diagnostic(self) -> str:
        # Snapshot under the lock: joining the deque while the drain
        # thread appends raises, turning the diagnostic into a crash
        # that hides the failure it was written to explain.
        with self._stderr_lock:
            lines = list(self._stderr_tail)
        text = "\n".join(lines).strip()
        if self._database_url:
            text = text.replace(self._database_url, "<redacted>")
        return text

    def skew_hint(self) -> str:
        return (
            f"binary `{self.binary}`; MORPHOLOG_BIN selects the matching one, "
            f"and a session constructed directly opens unpinned"
        )

    def shutdown(self) -> None:
        """EOF on stdin, then reap the child, escalating terminate ->
        kill if it does not exit."""
        deadline = time.monotonic() + _SHUTDOWN_BUDGET

        def budget(share: float) -> float:
            # A share of what is LEFT, so an unresponsive stage cannot
            # spend the next one's time: the whole sequence stays
            # inside one ceiling instead of stacking waits.
            return max(0.0, (deadline - time.monotonic()) * share)

        if self.process.stdin is not None:
            try:
                self.process.stdin.close()
            except OSError:
                pass
        try:
            self.process.wait(timeout=budget(0.5))
        except subprocess.TimeoutExpired:
            self.process.terminate()
            try:
                self.process.wait(timeout=budget(0.5))
            except subprocess.TimeoutExpired:
                # SIGKILL cannot be caught, so this wait returns.
                self.process.kill()
                self.process.wait()
        # The child is gone: let the drain threads hit EOF, then close
        # the parent-side pipe wrappers they were reading.
        for thread in self._drains:
            thread.join(timeout=budget(0.5))
        for pipe in (self.process.stdout, self.process.stderr):
            if pipe is not None:
                try:
                    pipe.close()
                except OSError:
                    pass

    def _drain_stdout(self) -> None:
        stdout = self.process.stdout
        assert stdout is not None
        try:
            for line in stdout:
                self.responses.put(line)
        except (OSError, ValueError):
            # A stream that cannot be read further - a decode error
            # under strict UTF-8, a pipe closed under the reader - is
            # the end of the conversation as far as lockstep is
            # concerned; the sentinel below routes the waiting caller
            # onto the process-ended path instead of a silent hang.
            pass
        finally:
            self.responses.put(None)

    def _drain_stderr(self) -> None:
        stderr = self.process.stderr
        assert stderr is not None
        try:
            for line in stderr:
                with self._stderr_lock:
                    self._stderr_tail.append(line.rstrip("\n"))
        except (OSError, ValueError):
            pass


class _Socket:
    """The transport to a ``morpholog serve`` socket. Closing it ends
    this one conversation; the service goes on serving its other
    callers.

    The session's timeout stays on the socket, so it bounds the connect
    and each send as well as the wait for an answer: a service that
    stops reading cannot hold a send forever. The reader shares that
    socket, so it splits lines itself and reads again after a read
    times out, rather than ending the conversation."""

    def __init__(self, path: str, timeout: float | None) -> None:
        self.path = path
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        try:
            sock.connect(path)
        except OSError as exc:
            sock.close()
            raise MorphologError(f"cannot reach the service at `{path}`: {exc}") from None
        self._sock = sock
        self._answered = False
        self.responses: queue.Queue[str | None] = queue.Queue()
        self._reader = threading.Thread(target=self._drain, name=_READER, daemon=True)
        self._reader.start()

    def write(self, line: str) -> None:
        self._sock.sendall((line + "\n").encode("utf-8"))

    def write_failed(self, exc: Exception) -> str:
        return f"the request to the service at `{self.path}` could not be sent: {exc}"

    def ended(self) -> str:
        if self._answered:
            return f"the service at `{self.path}` closed the connection"
        # The service closes before its ready line on an OS user it does
        # not map, or on one at its connection limit, but a service that
        # stopped or failed looks the same from this side.
        return (
            f"the service at `{self.path}` closed the connection before it was "
            f"ready. It does this for an OS user that is not one of its "
            f"presenters and for one already at its connection limit, and a "
            f"service that stopped or failed looks the same; its log says which"
        )

    def diagnostic(self) -> str:
        return f"(the service at `{self.path}`)"

    def skew_hint(self) -> str:
        return f"the service at `{self.path}`; Session.connect opens unpinned"

    def shutdown(self) -> None:
        # Shutting the socket down wakes the reader's read with an EOF,
        # so the join below returns.
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self._reader.join(timeout=_SHUTDOWN_BUDGET)
        self._sock.close()

    def _drain(self) -> None:
        pending = bytearray()
        try:
            while True:
                try:
                    chunk = self._sock.recv(65536)
                except TimeoutError:
                    continue
                if not chunk:
                    break
                start = len(pending)
                pending += chunk
                while (end := pending.find(b"\n", start)) >= 0:
                    line = pending[: end + 1].decode("utf-8")
                    del pending[: end + 1]
                    start = 0
                    self._answered = True
                    self.responses.put(line)
        except (OSError, ValueError):
            # As for the child: a stream that cannot be read further
            # ends the conversation.
            pass
        finally:
            self.responses.put(None)


class Session:
    """A context manager over one lockstep conversation: a resident
    ``morpholog session`` child it spawns, or, through
    ``Session.connect``, one connection to a ``morpholog serve``
    socket.

    Opening waits for the ready line, and - when ``expected_version``
    or ``expected_model_hash`` is given - refuses to open against a
    binary of another version, or a programme whose canonical hash is
    not the one this deployment expects. Prefer the generated
    ``open_session`` and ``connect_service``, which pin both stamps
    this package was built with; construct ``Session`` or call
    ``Session.connect`` to open deliberately unpinned.

    ``timeout`` bounds how long each request waits for its RESPONSE in
    seconds (and the ready handshake); ``None`` waits indefinitely. Over
    a socket it also bounds the connect and the sending of each request;
    writing to a child's stdin is not bounded. It does not bound the
    call as a whole: a request that times out then
    reaps the child, which is capped separately at ``_SHUTDOWN_BUDGET``
    seconds, so the worst case a caller sees is roughly the two added
    together.

    The programme is pinned by the child at startup: editing the file
    does not change a running session, and rolling out a new model
    means starting new sessions and draining old ones.
    """

    def __init__(
        self,
        file: str,
        database_url: str,
        binary: str | None = None,
        timeout: float | None = None,
        expected_model_hash: str | None = None,
        expected_version: str | None = None,
    ) -> None:
        self.file = str(file)
        self.database_url = database_url
        self.binary = binary or os.environ.get("MORPHOLOG_BIN", "morpholog")
        self._open(
            _Child(self.binary, self.file, database_url),
            timeout,
            expected_model_hash,
            expected_version,
        )

    @property
    def process(self) -> subprocess.Popen[str] | None:
        """The ``morpholog session`` child this session spawned, or
        ``None`` for a connection to ``morpholog serve``. It is for a test
        that proves an unknown outcome is never retried: kill it while a
        ``propose`` waits, and the call raises ``MorphologOutcomeUnknown``,
        never a plain error."""
        return self._transport.process if isinstance(self._transport, _Child) else None

    @classmethod
    def connect(
        cls,
        socket_path: str,
        *,
        timeout: float | None = None,
        expected_model_hash: str | None = None,
        expected_version: str | None = None,
    ) -> Session:
        """One connection to a ``morpholog serve`` socket. The service
        chose the programme and holds the database login; this side
        brings only its OS user, which the service maps to a presenter.
        ``timeout`` also bounds the connect."""
        session = cls.__new__(cls)
        session._open(
            _Socket(str(socket_path), timeout),
            timeout,
            expected_model_hash,
            expected_version,
        )
        return session

    def _open(
        self,
        transport: _Child | _Socket,
        timeout: float | None,
        expected_model_hash: str | None,
        expected_version: str | None,
    ) -> None:
        self.timeout = timeout
        self._lock = threading.Lock()
        self._poisoned: str | None = None
        self._transport_ended = False
        self._row = 0
        self._transport = transport
        try:
            ready_line = self._next_line(self.timeout)
        except MorphologError:
            self._poison("the session never became ready")
            raise
        try:
            payload = json.loads(ready_line)
        except ValueError as exc:
            self._poison("the ready line did not parse")
            raise MorphologError(f"malformed session ready line: {exc}") from None
        # Before the strict parse and the protocol: a binary that states
        # another version is the reason either of those would differ. One
        # that states none is malformed, which the strict parse says.
        skew = (
            envelopes.version_skew(payload, expected_version)
            if expected_version is not None
            else None
        )
        if skew is not None:
            self._poison("version mismatch")
            raise MorphologError(f"{skew} ({transport.skew_hint()})")
        try:
            self.ready = envelopes.SessionReady.from_json(payload)
        except envelopes.EnvelopeError as exc:
            self._poison("the ready line did not parse")
            raise MorphologError(f"malformed session ready line: {exc}") from None
        if self.ready.protocol != PROTOCOL:
            self._poison("protocol mismatch")
            raise MorphologError(
                f"session speaks protocol {self.ready.protocol}, this client {PROTOCOL}"
            )
        if expected_model_hash is not None and self.ready.model_hash != expected_model_hash:
            self._poison("model hash mismatch")
            raise MorphologError(
                f"session pinned model {self.ready.model_hash}, expected {expected_model_hash}"
            )

    @property
    def model_hash(self) -> str:
        """The canonical rules-identity hash the session is pinned at."""
        return self.ready.model_hash

    # ------------------------------------------------------------
    # Lifecycle.
    # ------------------------------------------------------------

    def __enter__(self) -> Session:
        return self

    def __exit__(self, *exc_info: object) -> None:
        self.close()

    def close(self) -> None:
        """End the session: for a child, EOF on stdin, then reap it,
        escalating terminate -> kill if it does not exit; for a
        connection, close it."""
        with self._lock:
            if self._poisoned is None:
                self._poisoned = "the session is closed"
            self._end_transport()

    def _poison(self, reason: str) -> None:
        """Mark the session unusable and end its transport. A poisoned
        session refuses every later call: a late response line must
        never be read as the answer to a newer request."""
        if self._poisoned is None:
            self._poisoned = reason
        self._end_transport()

    def _end_transport(self) -> None:
        """Shut the transport down, once: a failure, the poisoning that
        follows it and a later close all ask for it."""
        if not self._transport_ended:
            self._transport.shutdown()
            self._transport_ended = True

    def _next_line(self, timeout: float | None) -> str:
        """One line from the other side, or an operational failure: EOF
        (the child died, the service hung up) and a timeout both break
        the lockstep."""
        try:
            line = self._transport.responses.get(timeout=timeout)
        except queue.Empty:
            raise MorphologError(f"the session did not answer within {timeout}s") from None
        if line is None:
            # The other side is finished, and stdout can close before the
            # last of stderr has been read. Ending the transport reaps the
            # child and joins the stderr reader, so the message is whole.
            self._end_transport()
            raise MorphologError(self._transport.ended())
        return line.rstrip("\n")

    # ------------------------------------------------------------
    # The one exchange seam.
    # ------------------------------------------------------------

    def _exchange(
        self,
        body: dict[str, object],
        *,
        commitful: bool,
        decode: Callable[[object, int], _T],
    ) -> _T:
        """Write one request line, wait for its one response line, and
        decode it - all in lockstep under the lock. Any break after the
        request has been flushed poisons the session; for a commitful
        request it raises outcome-unknown, because the database may
        have committed.

        ``decode(payload, expected_row)`` runs BEFORE the lock is
        released, and that placement is the contract: a decoder that
        ran afterwards would be judging this caller's response against
        a session another caller has already moved on."""
        with self._lock:
            if self._poisoned is not None:
                raise MorphologError(f"this session is unusable: {self._poisoned}")
            wire = json.dumps(body, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
            try:
                self._transport.write(wire)
            except (OSError, ValueError) as exc:
                # A failed write or flush does NOT prove nothing
                # crossed the boundary: part of the line, or all of it,
                # may have arrived, and the proposal may have committed,
                # before the failure surfaced here.
                self._poison("the request could not be written reliably")
                if commitful:
                    raise MorphologOutcomeUnknown(
                        "the proposal may have reached the session before the "
                        "write failed; the commit outcome is unknown - read the "
                        f"record before re-submitting.\n{self._transport.diagnostic()}"
                    ) from None
                raise MorphologError(self._transport.write_failed(exc)) from None
            self._row += 1
            expected_row = self._row
            try:
                line = self._next_line(self.timeout)
            except MorphologError as exc:
                self._poison(str(exc))
                if commitful:
                    raise MorphologOutcomeUnknown(
                        f"request {expected_row} was submitted but no response arrived; "
                        f"the commit outcome is unknown - read the record before "
                        f"re-submitting. ({exc})"
                    ) from None
                raise
            try:
                payload = json.loads(line)
            except ValueError:
                self._poison("a response line did not parse as JSON")
                message = f"malformed session response: {line[:200]!r}"
                if commitful:
                    raise MorphologOutcomeUnknown(message) from None
                raise MorphologError(message) from None
            if isinstance(payload, dict) and payload.get("status") == "error":
                try:
                    receipt = envelopes.SessionErrorReceipt.from_json(payload)
                except Exception as exc:
                    # An error without the stable code is drift, and a
                    # drifted stream cannot be trusted to stay in step.
                    self._poison("an error response did not match the receipt contract")
                    message = f"uncoded session error: {exc}"
                    if commitful:
                        raise MorphologOutcomeUnknown(message) from None
                    raise MorphologError(message) from None
                if receipt.row != expected_row:
                    self._poison("response row does not match the request")
                    message = (
                        f"session answered row {receipt.row} to request {expected_row}"
                    )
                    if commitful:
                        raise MorphologOutcomeUnknown(message)
                    raise MorphologError(message)
                if receipt.code == "commit_outcome_unknown":
                    # The runtime's own verdict of "unknown": the
                    # response arrived, so the wire is in step and the
                    # session stays usable - unlike a lost response.
                    raise MorphologOutcomeUnknown(
                        f"session request {receipt.row}: {receipt.error}"
                    )
                if commitful and receipt.code not in envelopes.PROPOSE_ERROR_CODES:
                    # Only a published code can say a proposal did not
                    # commit; an unrecognised one says nothing either way.
                    raise MorphologOutcomeUnknown(
                        f"session request {receipt.row}: unpublished error code "
                        f"{receipt.code!r}: {receipt.error}"
                    )
                raise MorphologRequestError(
                    receipt.code, receipt.error, receipt.row, receipt.kind, receipt.parameter
                )
            try:
                return decode(payload, expected_row)
            except _ResponseContract as exc:
                self._poison(exc.poison)
                if commitful:
                    raise MorphologOutcomeUnknown(exc.detail) from None
                raise MorphologError(exc.detail) from None
            except Exception as exc:
                # A broken contract raises EnvelopeError, and a defect in
                # a decoder must not pass for a decided outcome either:
                # anything a decoder throws means the response was not
                # understood, and a submitted proposal whose response was
                # not understood is UNDECIDED - the
                # one thing this client must never report as an
                # ordinary error. BaseException is deliberately not
                # caught: an interrupt still means what it says.
                self._poison("a response did not match the pinned client contract")
                detail = f"response decoder failed: {exc}"
                if commitful:
                    raise MorphologOutcomeUnknown(detail) from None
                raise MorphologError(detail) from None

    # ------------------------------------------------------------
    # The operations.
    # ------------------------------------------------------------

    def propose(
        self,
        transformation: str,
        actor: str,
        args_named: dict[str, object],
        explain_on_reject: bool = False,
        returning: Sequence[tuple[str, dict[str, str]]] | None = None,
    ) -> envelopes.Committed | envelopes.Rejected:
        """Propose a change through the session: it commits only if
        everything it touches still obeys every rule; a refusal is a lawful outcome, returned as
        ``Rejected``.

        ``returning`` names derived claims, each with the fields that find
        it. ``Committed.returned`` then holds their rows as the act left
        them, with no later act in them. Asking does not change the rules
        that decide: rows that cannot be worked out are a
        ``ReturnedError`` beside the commit. Asking reads more, so the act
        can need a retry more often."""
        body: dict[str, object] = {
            "op": "propose",
            "transformation": transformation,
            "actor": actor,
            "args_named": dict(args_named),
        }
        if explain_on_reject:
            body["explain_on_reject"] = True
        if returning is not None:
            body["return"] = [{"derived": name, "where": dict(where)} for name, where in returning]
        return self._exchange(
            body,
            commitful=True,
            decode=functools.partial(
                _decode_receipt, asked=None if returning is None else len(returning)
            ),
        )

    def transact(
        self, acts: list[dict[str, object]]
    ) -> envelopes.AtomicCommitted | envelopes.AtomicRejected:
        """Propose several acts as one decision through the session, as
        on the one-shot client: every act or none, each act seeing what
        the acts before it staged. A known error of the whole batch - an
        empty batch included - is a coded ``MorphologRequestError``
        (``retriable`` for ``serialization_failure`` and
        ``deadlock_detected``), exactly as on the one-shot client; the
        session stays in step."""
        body: dict[str, object] = {"op": "transact", "acts": [dict(a) for a in acts]}
        return self._exchange(body, commitful=True, decode=_decode_atomic)

    def explain(
        self, transformation: str, actor: str, args_named: dict[str, object]
    ) -> envelopes.Explanation:
        """The one-shot ``explain`` through the session: would this act be
        admitted against the state as it is now, and if not, which rule
        refuses it, under which bindings. Nothing is recorded - no claim,
        audit row, rejection row or intent - so it can be asked as often
        as a loop likes. A kernel error is a verdict in the explanation
        (``ErrorRejection``), not an exception; an unknown transformation
        or bad arguments raise ``MorphologRequestError``; a lost response
        is a plain ``MorphologError``, never outcome-unknown, since
        nothing could have committed. An admissible answer is a rehearsal,
        not a reservation: it does not check the actor-assertion policy,
        hold a snapshot, or promise that a later ``propose`` commits."""
        body: dict[str, object] = {
            "op": "explain",
            "transformation": transformation,
            "actor": actor,
            "args_named": dict(args_named),
        }
        return self._exchange(body, commitful=False, decode=_decode_explanation)

    def explain_acts(self, acts: list[dict[str, object]]) -> envelopes.ExplainedActs:
        """``transact``'s acts explained as one decision, through the
        session: each act against the state the acts before it would
        leave, all at one decision time, ending at the first that is not
        admissible. Nothing is recorded. It is the kernel's verdict over
        the sequence, not a promise that ``transact`` commits: actor
        policy is not checked, and a later transaction has its own time
        and state. A malformed or empty batch raises
        ``MorphologRequestError``, as for ``transact``."""
        body: dict[str, object] = {"op": "explain_acts", "acts": [dict(a) for a in acts]}
        decode = functools.partial(_decode_explained_acts, requested=len(acts))
        return self._exchange(body, commitful=False, decode=decode)

    def submit(
        self,
        request: Request,
        actor: str,
        explain_on_reject: bool = False,
        returning: Sequence[tuple[str, dict[str, str]]] | None = None,
    ) -> envelopes.Committed | envelopes.Rejected:
        """Commit a generated request model through the session: its
        class names the transformation, its fields encode themselves.
        ``returning`` is as on ``propose``."""
        return self.propose(
            request.TRANSFORMATION,
            actor,
            request.to_args_named(),
            explain_on_reject=explain_on_reject,
            returning=returning,
        )

    def submit_all(
        self, acts: Sequence[tuple[Request, str]]
    ) -> envelopes.AtomicCommitted | envelopes.AtomicRejected:
        """``transact`` over generated request models, each with the
        actor who proposes it, as on the one-shot client."""
        return self.transact(_act_rows(acts))

    def claims(
        self, *predicates: str, as_of: str | None = None
    ) -> list[envelopes.ClaimRead]:
        """The bare claims read, as on the one-shot client: the claims
        table is the authority, an unknown predicate matches nothing."""
        body = self._claims_body(predicates, named=False, as_of=as_of)
        return self._read_rows(body, envelopes.ClaimRead.from_json)

    def claims_named(
        self,
        *predicates: str,
        as_of: str | None = None,
        where: dict[str, str] | None = None,
    ) -> list[envelopes.NamedClaimRead]:
        """The named claims read: the programme the session pinned is
        the authority; skew is a hard session error, not a request
        error."""
        body = self._claims_body(predicates, named=True, as_of=as_of)
        if where:
            body["where"] = dict(where)
        return self._read_rows(body, envelopes.NamedClaimRead.from_json)

    def derived(self, name: str, *, as_of: str | None = None) -> list[envelopes.ClaimInstance]:
        """Compute a read-side view through the session - always live,
        never the refresh cache, as on the one-shot client."""
        body = self._derived_body(name, named=False, as_of=as_of)
        return self._read_rows(body, envelopes.ClaimInstance.from_json)

    def derived_named(
        self, name: str, *, as_of: str | None = None, where: dict[str, str] | None = None
    ) -> list[envelopes.NamedClaim]:
        """``derived`` with each row's arguments decoded by declared
        field name."""
        body = self._derived_body(name, named=True, as_of=as_of)
        if where:
            body["where"] = dict(where)
        return self._read_rows(body, envelopes.NamedClaim.from_json)

    def audit(
        self,
        after: str | None = None,
        *,
        mentions: str | None = None,
        limit: int | None = None,
    ) -> list[envelopes.AuditRow]:
        """The audit tail through the session, as on the one-shot client:
        committed transitions in the canonical order, ``after`` resuming
        strictly after a seen transition id, rows at or after the order of
        a writer still in flight withheld for a later call and never
        skipped. ``mentions`` as on the one-shot client.

        The answer arrives whole, not streamed, so a resident loop should
        pass ``limit``: at most that many rows come back, and the next call
        resumes ``after`` the last of them. A full page does not mean more
        rows are waiting, and a short one does not mean the tail is done;
        keep reading until a call returns nothing.

        A database that cannot give a sound resume horizon ends the
        session rather than answering with a short list."""
        body = self._audit_body(after, False, mentions, limit)
        return self._read_rows(body, envelopes.AuditRow.from_json)

    def audit_named(
        self,
        after: str | None = None,
        *,
        mentions: str | None = None,
        limit: int | None = None,
    ) -> list[envelopes.AuditRowNamed]:
        """``audit`` with asserted and retracted claims decoded by
        declared field name under the programme the session pinned."""
        body = self._audit_body(after, True, mentions, limit)
        return self._read_rows(body, envelopes.AuditRowNamed.from_json)

    def rejections(
        self, *, limit: int = 100, mentions: str | None = None
    ) -> list[envelopes.RejectionRow]:
        """The most recent refusals, newest first, as on the one-shot
        client, with the values the refused rule was reading where the
        kernel could pin them.

        **An operational floor, not a ledger.** Writes are at-most-once and
        happen after rollback, so a storm or an insert failure can leave a
        refusal unrecorded; audit remains the only legitimacy-grade record.
        Read a row as a lead to follow, and never as proof of what did or
        did not happen."""
        body: dict[str, object] = {"limit": limit, "op": "rejections"}
        if _subject(mentions) is not None:
            body["mentions"] = mentions
        return self._read_rows(body, envelopes.RejectionRow.from_json)

    def ping(self) -> envelopes.SessionReady:
        """Check the session can reach its database and that the database's
        recorded migrations still suit its binary, then answer with the
        ready line again. An answer says both held just now; it does not promise the next
        proposal will commit. A session that cannot reach its database
        ends, and this raises like any lost response. A ready line other
        than the handshake's poisons the session."""
        return self._exchange({"op": "ping"}, commitful=False, decode=self._decode_ping)

    def _decode_ping(self, payload: object, _expected_row: int) -> envelopes.SessionReady:
        try:
            ready = envelopes.SessionReady.from_json(payload)
        except envelopes.EnvelopeError as exc:
            raise _ResponseContract(
                "a ping response did not match the ready line contract",
                f"malformed ping response: {exc}",
            ) from None
        if ready != self.ready:
            raise _ResponseContract(
                "a ping answered with another ready line",
                f"the session answered a ping with {ready}, not its handshake's {self.ready}",
            )
        return ready

    def _audit_body(
        self,
        after: str | None,
        named: bool,
        mentions: str | None,
        limit: int | None,
    ) -> dict[str, object]:
        body: dict[str, object] = {"op": "audit"}
        if after is not None:
            body["after"] = after
        if named:
            body["named"] = True
        if _subject(mentions) is not None:
            body["mentions"] = mentions
        if limit is not None:
            body["limit"] = limit
        return body

    def _claims_body(
        self, predicates: tuple[str, ...], named: bool, as_of: str | None
    ) -> dict[str, object]:
        body: dict[str, object] = {"op": "claims"}
        if predicates:
            body["predicates"] = list(predicates)
        if named:
            body["named"] = True
        if as_of is not None:
            body["as_of"] = as_of
        return body

    def _derived_body(self, name: str, named: bool, as_of: str | None) -> dict[str, object]:
        body: dict[str, object] = {"name": name, "op": "derived"}
        if named:
            body["named"] = True
        if as_of is not None:
            body["as_of"] = as_of
        return body

    def _read_rows(self, body: dict[str, object], parse: Callable[[object], _T]) -> list[_T]:
        """One read exchange, decoded into `cls` rows under the lock. A
        row that does not match the pinned contract poisons the
        session: the framing is intact, but a binary/client contract
        mismatch will not heal on the next call."""
        return self._exchange(body, commitful=False, decode=_decode_rows(parse))
