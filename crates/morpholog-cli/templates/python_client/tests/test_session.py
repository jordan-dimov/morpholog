"""The Session seam, pinned against a scripted stub binary and the
SAME golden transcript the Rust session test records against a real
database: the requests this client must emit byte-identically, the
responses it must parse, and the lifecycle rules - a broken lockstep
poisons the whole session, and a lost response to a submitted propose
is an UNKNOWN outcome, never a plain error."""

import json
import os
import sys
import tempfile
import time
import threading
import unittest
from decimal import Decimal
from pathlib import Path
from unittest import mock

from _support import GOLDEN_DIR

from python_client import envelopes
from python_client.session import (
    MorphologOutcomeUnknown,
    MorphologRequestError,
    Session,
    _Child,
)
from python_client.adapter import MorphologError

TRANSCRIPT = GOLDEN_DIR.parent / "session" / "transcript.ndjson"

# A scripted stand-in for `morpholog session`, mode-selected by
# SESSION_STUB_MODE. The transcript mode replays the pinned golden:
# ready first, then the pinned response for each request received
# (recording what arrived, so the emit half can be asserted).
_STUB = r'''
import json, os, sys, time

mode = os.environ.get("SESSION_STUB_MODE", "transcript")
record = os.environ.get("SESSION_STUB_RECORD")

if mode == "ignore_eof_and_sigterm":
    import signal

    signal.signal(signal.SIGTERM, signal.SIG_IGN)


def note(line):
    if record:
        with open(record, "a", encoding="utf-8") as f:
            f.write(line.rstrip("\n") + "\n")


def say(line):
    sys.stdout.write(line.rstrip("\n") + "\n")
    sys.stdout.flush()


ready = {
    "identity": "open",
    "model_hash": "sha256:" + "1" * 64,
    "morpholog_version": os.environ.get("SESSION_STUB_VERSION", "0.0.0"),
    "program": "stub",
    "protocol": 2 if mode == "bad_protocol" else 1,
    "status": "ready",
}
if mode == "skewed_everything":
    ready.update({"morpholog_version": "9.9.9", "protocol": 999, "novel": 1})
if mode == "novel_ready_field":
    ready["novel"] = 1
if mode == "ready_without_version":
    del ready["morpholog_version"]
READY = json.dumps(ready, separators=(",", ":"), sort_keys=True)

note("ARGV " + json.dumps(sys.argv))
note("HAS_DATABASE_URL " + str("DATABASE_URL" in os.environ))

if mode == "no_ready":
    sys.stderr.write("cannot connect: " + os.environ.get("DATABASE_URL", "") + "\n")
    sys.exit(3)
if mode == "exit_after_ready":
    say(READY)
    sys.exit(0)
if mode == "never_ready":
    time.sleep(30)
    sys.exit(3)

if mode == "transcript":
    lines = open(os.environ["SESSION_TRANSCRIPT"], encoding="utf-8").read().splitlines()
    say(lines[0])
    responses = lines[2::2]
    i = 0
    for request in sys.stdin:
        note(request)
        say(responses[i])
        i += 1
    sys.exit(0)

say(READY)
committed = json.dumps(
    {
        "actor": {"type": "subject", "value": "café"},
        "asserted_claims": [],
        "new_claims": 0,
        "emitted_intents": [],
        "drawn_subjects": [],
        "retracted_claims": [],
        "row": 99 if mode == "wrong_row" else 1,
        "status": "committed",
        "transition_id": "00000000-0000-0000-0000-000000000000",
    },
    separators=(",", ":"),
    sort_keys=True,
)
n = 0
for request in sys.stdin:
    n += 1
    note(request)
    if mode == "die_after_ready":
        sys.exit(4)
    if mode == "hang_after_ready":
        time.sleep(30)
    if mode == "garbage_after_ready":
        say("this is not json")
    elif mode == "uncoded_error":
        say(json.dumps({"error": "prose only", "row": n, "status": "error"}))
    elif mode == "wrong_row_error":
        say(json.dumps({"code": "kernel_error", "error": "x", "row": 99, "status": "error"}))
    elif mode == "commit_outcome_unknown_receipt":
        say(json.dumps({"code": "commit_outcome_unknown", "error": "the commit outcome is unknown - read the record before re-submitting: connection reset by peer", "row": n, "status": "error"}))
    elif mode == "explain_error":
        say(json.dumps({"row": n, "transition": {"actor": "teller", "args": ["a", "9"], "transformation": "restate"}, "verdict": {"rejected": {"kind": "error", "message": "type mismatch: bind_one matched 2 candidates; expected exactly one: Balance(account, prior)"}}}))
    elif mode == "explain_acts":
        opened = {"actor": "teller", "args": ["a1"], "transformation": "open"}
        say(json.dumps({"acts": [{"transition": opened, "verdict": "admissible"}], "row": n}))
    elif mode == "transact_rejected":
        compared = {"op": "<=", "left": {"type": "decimal", "value": "2"}, "right": {"type": "decimal", "value": "1"}}
        say(json.dumps({"act": 1, "compared": compared, "reason": "require `Account(account)` failed", "row": n, "status": "rejected"}))
    elif mode == "empty_batch_receipt":
        say(json.dumps({"code": "invalid_request", "error": "an atomic batch needs at least one act", "row": n, "status": "error"}))
    elif mode == "unpublished_code_receipt":
        say(json.dumps({"code": "a_future_code", "error": "x", "row": n, "status": "error"}))
    elif mode == "not_committed_receipt":
        say(json.dumps({"code": "not_committed", "error": "the proposal was not committed: check constraint", "row": n, "status": "error"}))
    elif mode == "bogus_rows":
        say(json.dumps([{"bogus": True}]))
    elif mode == "bad_tag_in_receipt":
        say(
            json.dumps(
                {
                    "actor": {"type": "unknown-new-tag", "value": "a"},
                    "asserted_claims": [],
                    "new_claims": 0,
                    "emitted_intents": [],
                    "drawn_subjects": [],
                    "retracted_claims": [],
                    "row": n,
                    "status": "committed",
                    "transition_id": "00000000-0000-0000-0000-000000000000",
                }
            )
        )
    elif mode == "wrong_value_in_receipt":
        say(committed.replace('"transition_id":"00000000-0000-0000-0000-000000000000"', '"transition_id":7').replace('"row":1', f'"row":{n}'))
    elif mode == "bad_tag_in_row":
        say(json.dumps([{"args": [{"type": "unknown-new-tag", "value": "a"}], "predicate": "P"}]))
    elif mode == "bad_row_in_error":
        say(json.dumps({"code": "kernel_error", "error": "x", "row": "not-an-int", "status": "error"}))
    elif mode == "binary_garbage":
        sys.stdout.buffer.write(b"\xff\xfe\n")
        sys.stdout.buffer.flush()
    elif mode == "stderr_flood":
        sys.stderr.write("x" * 1000000)
        sys.stderr.flush()
        say("[]")
    elif mode == "empty_rows":
        say("[]")
    elif mode == "other_ready":
        say(READY.replace("1" * 64, "2" * 64))
    elif mode == "slow_echo":
        time.sleep(0.2)
        say("[]")
    elif mode == "row_echo":
        # Answers each request with ITS row, so concurrent proposers
        # can be told apart - the default reply is always row 1.
        time.sleep(0.05)
        say(
            json.dumps(
                {
                    "actor": {"type": "subject", "value": "a"},
                    "asserted_claims": [],
                    "new_claims": 0,
                    "emitted_intents": [],
                    "drawn_subjects": [],
                    "retracted_claims": [],
                    "row": n,
                    "status": "committed",
                    "transition_id": "00000000-0000-0000-0000-000000000000",
                },
                separators=(",", ":"),
                sort_keys=True,
            )
        )
    else:
        say(committed)
if mode in ("ignore_eof", "ignore_eof_and_sigterm"):
    time.sleep(60)
'''


class SessionHarness(unittest.TestCase):
    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._dir.cleanup)
        stub = Path(self._dir.name) / "stub.py"
        stub.write_text(_STUB, encoding="utf-8")
        launcher = Path(self._dir.name) / "morpholog-stub"
        launcher.write_text(f"#!{sys.executable}\n{_STUB}", encoding="utf-8")
        launcher.chmod(0o755)
        self.binary = str(launcher)
        self.record = Path(self._dir.name) / "requests.log"

    def env(self, mode, **extra):
        os.environ["SESSION_STUB_MODE"] = mode
        os.environ["SESSION_STUB_RECORD"] = str(self.record)
        os.environ["SESSION_TRANSCRIPT"] = str(TRANSCRIPT)
        for key, value in extra.items():
            os.environ[key] = value
        self.addCleanup(os.environ.pop, "SESSION_STUB_MODE", None)
        self.addCleanup(os.environ.pop, "SESSION_STUB_RECORD", None)
        self.addCleanup(os.environ.pop, "SESSION_TRANSCRIPT", None)

    def session(self, mode="transcript", timeout=10.0, **kwargs):
        self.env(mode)
        return Session(
            "rules.morph",
            "postgres://user:secret@db/prod",
            binary=self.binary,
            timeout=timeout,
            **kwargs,
        )

    def recorded(self):
        lines = self.record.read_text(encoding="utf-8").splitlines()
        return [line for line in lines if not line.startswith(("ARGV ", "HAS_DATABASE_URL "))]

    def stub_meta(self):
        lines = self.record.read_text(encoding="utf-8").splitlines()
        argv = json.loads(next(line for line in lines if line.startswith("ARGV "))[5:])
        has_url = next(line for line in lines if line.startswith("HAS_DATABASE_URL "))
        return argv, has_url.endswith("True")


class TranscriptConversation(SessionHarness):
    def test_the_pinned_conversation_end_to_end(self):
        """Every request the transcript pins is emitted byte-identically,
        and every pinned response parses to its typed outcome."""
        transcript = TRANSCRIPT.read_text(encoding="utf-8").splitlines()
        pinned_requests = transcript[1::2]
        pinned_ready = json.loads(transcript[0])
        with self.session() as s:
            self.assertEqual(s.model_hash, pinned_ready["model_hash"])
            one = s.propose(
                "open_account", "teller", {"account": "acct_1", "opened_on": "2026-01-15"}
            )
            self.assertIsInstance(one, envelopes.Committed)
            two = s.propose(
                "post_balance", "teller", {"account": "acct_1", "figure": "100"}
            )
            self.assertIsInstance(two, envelopes.Committed)
            three = s.propose(
                "post_balance",
                "teller",
                {"account": "ghost", "figure": "5"},
                explain_on_reject=True,
            )
            self.assertIsInstance(three, envelopes.Rejected)
            self.assertEqual(three.rule, "balances_name_an_account")
            self.assertIsNotNone(three.explanation)
            # A rehearsal between proposals: admissible, refused with its
            # witness, and a malformed one, none of them recorded.
            rehearsed = s.explain(
                "post_balance", "teller", {"account": "acct_1", "figure": "7"}
            )
            self.assertTrue(rehearsed.admissible)
            refused_rehearsal = s.explain(
                "post_balance", "teller", {"account": "ghost", "figure": "5"}
            )
            self.assertIsInstance(refused_rehearsal.rejection, envelopes.InvariantRejection)
            self.assertEqual(refused_rehearsal.rejection.name, "balances_name_an_account")
            self.assertEqual(refused_rehearsal.rejection.witness[0].value, "ghost")
            with self.assertRaises(MorphologRequestError) as missing_figure:
                s.explain("post_balance", "teller", {"account": "acct_1"})
            self.assertEqual(missing_figure.exception.code, "invalid_arguments")
            self.assertEqual(missing_figure.exception.parameter, "figure")
            self.assertNotIn("morpholog schema", missing_figure.exception.error)
            accounts = s.claims_named("Account")
            self.assertEqual(accounts[0].args["account"], "acct_1")
            balances = s.claims_named("Balance", where={"figure": "100"})
            self.assertEqual(len(balances), 1)
            totals = s.derived_named("BookTotal")
            self.assertEqual(totals[0].args["total"], "100")
            with self.assertRaises(MorphologRequestError) as refused:
                s.propose("no_such_act", "teller", {})
            self.assertEqual(refused.exception.code, "unknown_transformation")
            self.assertIsNone(refused.exception.parameter)
            with self.assertRaises(MorphologRequestError) as bad_as_of:
                s.claims(as_of="not-a-coordinate")
            self.assertEqual(bad_as_of.exception.code, "invalid_arguments")
            # Refused outside the argument codec: no request key to name.
            self.assertIsNone(bad_as_of.exception.parameter)
            # Reads between two proposals: the resident loop's shape.
            history = s.audit_named()
            self.assertEqual(
                [row.transformation_name for row in history], ["open_account", "post_balance"]
            )
            self.assertEqual(history[0].asserted_claims[0].args["account"], "acct_1")
            self.assertEqual(len(s.audit(limit=1)), 1)
            refusals = s.rejections()
            self.assertEqual(refusals[0].rule, "balances_name_an_account")
            self.assertEqual(s.ping(), s.ready)
            with self.assertRaises(MorphologRequestError) as unknown_cursor:
                s.audit(after="00000000-0000-0000-0000-000000000000")
            self.assertEqual(unknown_cursor.exception.code, "invalid_arguments")
            after_reads = s.propose(
                "open_account", "teller", {"account": "acct_2", "opened_on": "2026-02-01"}
            )
            self.assertIsInstance(after_reads, envelopes.Committed)
            # Request errors do not poison: the session still answers.
            self.assertFalse(s._poisoned)
        self.assertEqual(self.recorded(), pinned_requests)

    def test_a_ping_answered_with_another_ready_line_poisons(self):
        with self.session("other_ready") as s:
            with self.assertRaises(MorphologError) as other:
                s.ping()
            self.assertIn("not its handshake's", str(other.exception))
            self.assertIsNotNone(s._poisoned)

    def test_audit_and_rejections_send_the_one_shot_parameters(self):
        with self.session("empty_rows") as s:
            self.assertEqual(s.audit(), [])
            self.assertEqual(
                s.audit_named("t1", mentions="acct_1", limit=5), []
            )
            self.assertEqual(s.rejections(limit=3, mentions="acct_1"), [])
            with self.assertRaises(ValueError):
                s.audit(mentions="")
            with self.assertRaises(ValueError):
                s.rejections(mentions="")
        self.assertEqual(
            [json.loads(line) for line in self.recorded()],
            [
                {"op": "audit"},
                {
                    "after": "t1",
                    "limit": 5,
                    "mentions": "acct_1",
                    "named": True,
                    "op": "audit",
                },
                {"limit": 3, "mentions": "acct_1", "op": "rejections"},
            ],
        )

    def test_a_request_error_is_not_a_poisoned_session(self):
        with self.session() as s:
            s.propose("open_account", "teller", {"account": "acct_1", "opened_on": "2026-01-15"})
            self.assertIsNone(s._poisoned)

    def test_the_runtimes_own_unknown_verdict_is_outcome_unknown_but_not_poison(self):
        # The receipt ARRIVED, so lockstep holds and the session stays
        # usable; what is unknown is the database's side. A LOST
        # response poisons (the tests below); this must not.
        with self.session("commit_outcome_unknown_receipt") as s:
            with self.assertRaises(MorphologOutcomeUnknown) as unknown:
                s.propose("open_account", "teller", {"account": "a", "opened_on": "2026-01-15"})
            self.assertIn("read the record", str(unknown.exception))
            self.assertIsNone(s._poisoned)
            with self.assertRaises(MorphologOutcomeUnknown):
                s.propose("open_account", "teller", {"account": "b", "opened_on": "2026-01-15"})
            self.assertIsNone(s._poisoned, "still answering, still in step")

    def test_transact_answers_with_the_one_decision_in_step(self):
        acts = [{"transformation": "open", "actor": "teller", "args_named": {"id": "a1"}}]
        with self.session("transact_rejected") as s:
            rejected = s.transact(acts)
            self.assertIsInstance(rejected, envelopes.AtomicRejected)
            self.assertEqual(rejected.act, 1)
            self.assertEqual(rejected.compared.left, Decimal("2"))
            self.assertIsNone(s._poisoned)
        request = json.loads(self.recorded()[0])
        self.assertEqual(request["op"], "transact")
        self.assertEqual(request["acts"], acts)

    def test_submit_all_sends_one_act_per_request_and_actor(self):
        class Open:
            TRANSFORMATION = "open"

            def __init__(self, id):
                self.id = id

            def to_args_named(self):
                return {"id": self.id}

        with self.session("transact_rejected") as s:
            rejected = s.submit_all([(Open("a1"), "teller"), (Open("a2"), "manager")])
            self.assertIsInstance(rejected, envelopes.AtomicRejected)
        request = json.loads(self.recorded()[0])
        self.assertEqual(request["op"], "transact")
        self.assertEqual(
            request["acts"],
            [
                {"transformation": "open", "actor": "teller", "args_named": {"id": "a1"}},
                {"transformation": "open", "actor": "manager", "args_named": {"id": "a2"}},
            ],
        )

    def test_an_empty_batch_is_the_runtimes_coded_refusal_on_both_transports(self):
        # The runtime owns the contract: the session sends the empty
        # batch and relays the coded receipt, as the one-shot does.
        with self.session("empty_batch_receipt") as s:
            with self.assertRaises(MorphologRequestError) as refused:
                s.transact([])
            self.assertEqual(refused.exception.code, "invalid_request")
            self.assertIsNone(s._poisoned)
        self.assertEqual(json.loads(self.recorded()[0])["acts"], [])

    def test_explain_acts_sends_the_transact_body_and_reads_the_explanations(self):
        acts = [{"transformation": "open", "actor": "teller", "args_named": {"id": "a1"}}]
        with self.session("explain_acts") as s:
            explained = s.explain_acts(acts)
            self.assertTrue(explained.admissible)
            self.assertEqual(explained.acts[0].transition.transformation, "open")
            self.assertIsNone(s._poisoned)
        self.assertEqual(json.loads(self.recorded()[0]), {"op": "explain_acts", "acts": acts})

    def test_an_explain_acts_answer_short_of_the_acts_sent_is_a_broken_contract(self):
        # The stub explains one act and admits it; two were sent.
        acts = [{"transformation": "open", "actor": "teller", "args_named": {"id": i}} for i in "ab"]
        with self.session("explain_acts") as s:
            with self.assertRaises(MorphologError) as err:
                s.explain_acts(acts)
            self.assertIn("1 explanations for 2 acts", str(err.exception))
            self.assertIsNotNone(s._poisoned)

    def test_an_explain_acts_for_the_wrong_row_is_plain_error_and_poisons(self):
        with self.session("wrong_row") as s:
            with self.assertRaises(MorphologError) as err:
                s.explain_acts([{"transformation": "open", "actor": "teller", "args_named": {}}])
            self.assertNotIsInstance(err.exception, MorphologOutcomeUnknown)
            self.assertIsNotNone(s._poisoned)

    def test_a_kernel_error_on_an_explain_is_a_verdict_not_a_broken_exchange(self):
        # The one-shot command's distinction, kept: a kernel error is the
        # explanation's own verdict, so the loop reads it and goes on.
        with self.session("explain_error") as s:
            explained = s.explain("restate", "teller", {"account": "a", "figure": "9"})
            self.assertIsInstance(explained.rejection, envelopes.ErrorRejection)
            self.assertIn("matched 2 candidates", explained.rejection.message)
            self.assertIsNone(s._poisoned)
        self.assertEqual(json.loads(self.recorded()[0])["op"], "explain")

    def test_an_explain_for_the_wrong_row_is_plain_error_and_poisons(self):
        # Nothing an explain asks can commit, so a broken exchange is an
        # ordinary error - never outcome-unknown - and the session, no
        # longer in step, refuses what follows.
        with self.session("wrong_row") as s:
            with self.assertRaises(MorphologError) as err:
                s.explain("post_balance", "teller", {"account": "a", "figure": "7"})
            self.assertNotIsInstance(err.exception, MorphologOutcomeUnknown)
            self.assertIsNotNone(s._poisoned)

    def test_a_not_committed_receipt_is_a_coded_refusal(self):
        with self.session("not_committed_receipt") as s:
            with self.assertRaises(MorphologRequestError) as refused:
                s.propose("open_account", "teller", {"account": "a", "opened_on": "2026-01-15"})
            self.assertEqual(refused.exception.code, "not_committed")
            self.assertNotIsInstance(refused.exception, MorphologOutcomeUnknown)
            self.assertIsNone(s._poisoned)


    def test_an_unpublished_code_on_a_proposal_is_outcome_unknown(self):
        # Only a published code can say a proposal did not commit. A code
        # outside the schema is drift, so the session stops trusting the
        # stream as well.
        with self.session("unpublished_code_receipt") as s:
            with self.assertRaises(MorphologOutcomeUnknown) as unknown:
                s.propose("open_account", "teller", {"account": "a", "opened_on": "2026-01-15"})
            self.assertIn("a_future_code", str(unknown.exception))
            self.assertIsNotNone(s._poisoned)


class Lifecycle(SessionHarness):
    def test_a_timeout_poisons_and_is_outcome_unknown_for_a_propose(self):
        s = self.session(mode="hang_after_ready", timeout=0.3)
        with self.assertRaises(MorphologOutcomeUnknown):
            s.propose("t", "a", {})
        # A late line must never answer a newer request: the session
        # refuses everything after the break.
        with self.assertRaises(MorphologError):
            s.claims()
        self.assertIsNotNone(s.process.poll())

    def test_killing_the_child_during_a_propose_is_outcome_unknown(self):
        # The test an embedder writes against the supported name: the
        # child dies while the proposal waits, so its outcome is unknown.
        s = self.session(mode="hang_after_ready", timeout=10.0)
        killer = threading.Timer(0.3, s.process.kill)
        killer.start()
        self.addCleanup(killer.cancel)
        with self.assertRaises(MorphologOutcomeUnknown):
            s.propose("t", "a", {})
        self.assertIsNotNone(s.process.poll())

    def test_process_death_after_a_propose_is_outcome_unknown(self):
        s = self.session(mode="die_after_ready")
        with self.assertRaises(MorphologOutcomeUnknown):
            s.propose("t", "a", {})

    def test_a_timeout_on_an_explain_is_plain_operational(self):
        s = self.session(mode="hang_after_ready", timeout=0.3)
        with self.assertRaises(MorphologError) as err:
            s.explain("post_balance", "teller", {"account": "a", "figure": "7"})
        self.assertNotIsInstance(err.exception, MorphologOutcomeUnknown)
        self.assertIsNotNone(s._poisoned)

    def test_process_death_on_a_read_is_plain_operational(self):
        s = self.session(mode="die_after_ready")
        with self.assertRaises(MorphologError) as err:
            s.claims()
        self.assertNotIsInstance(err.exception, MorphologOutcomeUnknown)

    def test_malformed_stdout_poisons(self):
        s = self.session(mode="garbage_after_ready")
        with self.assertRaises(MorphologError):
            s.claims()
        with self.assertRaises(MorphologError):
            s.claims()

    def test_a_receipt_for_the_wrong_row_is_outcome_unknown(self):
        s = self.session(mode="wrong_row")
        with self.assertRaises(MorphologOutcomeUnknown):
            s.propose("t", "a", {})

    def test_a_wrong_row_error_receipt_is_also_outcome_unknown(self):
        # The coded receipt cannot be associated with the submitted
        # proposal once the row disagrees; commitful means unknown.
        s = self.session(mode="wrong_row_error")
        with self.assertRaises(MorphologOutcomeUnknown):
            s.propose("t", "a", {})
        self.assertIsNotNone(s._poisoned)

    def test_a_failed_write_after_child_exit_is_outcome_unknown(self):
        # The child exits right after ready; once it is gone, writing
        # the request fails - but a failed write does not prove zero
        # bytes crossed, so a propose is unknown, never plain error.
        s = self.session(mode="exit_after_ready")
        s.process.wait(timeout=10)
        with self.assertRaises(MorphologOutcomeUnknown):
            s.propose("t", "a", {})

    def test_a_failed_write_on_a_read_stays_plain_operational(self):
        s = self.session(mode="exit_after_ready")
        s.process.wait(timeout=10)
        with self.assertRaises(MorphologError) as err:
            s.claims()
        self.assertNotIsInstance(err.exception, MorphologOutcomeUnknown)

    def test_undecodable_stdout_fails_promptly_not_a_hang(self):
        # Invalid UTF-8 under the strict decoder kills the drain
        # thread's iterator; without the sentinel guard the caller
        # would block for the whole timeout (or forever without one).
        import time

        s = self.session(mode="binary_garbage", timeout=30.0)
        t0 = time.monotonic()
        with self.assertRaises(MorphologError):
            s.claims()
        self.assertLess(time.monotonic() - t0, 10.0, "must fail via the sentinel, not the timeout")
        self.assertIsNotNone(s._poisoned)

    def test_a_malformed_row_inside_a_valid_array_poisons(self):
        # The framing is intact, but a binary/client contract mismatch
        # will not heal on the next call.
        s = self.session(mode="bogus_rows")
        with self.assertRaises(MorphologError):
            s.claims()
        self.assertIsNotNone(s._poisoned)

    def test_an_uncoded_error_receipt_is_drift_and_poisons(self):
        s = self.session(mode="uncoded_error")
        with self.assertRaises(MorphologOutcomeUnknown):
            s.propose("t", "a", {})
        self.assertIsNotNone(s._poisoned)

    def test_concurrent_callers_are_serialised_not_interleaved(self):
        with self.session(mode="slow_echo") as s:
            results, errors = [], []

            def read():
                try:
                    results.append(s.claims())
                except Exception as exc:  # noqa: BLE001 - the test collects
                    errors.append(exc)

            threads = [threading.Thread(target=read) for _ in range(4)]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            self.assertEqual(errors, [])
            self.assertEqual(results, [[], [], [], []])

    def test_a_propose_receipt_is_decided_while_the_lock_is_held(self):
        """The regression for the false-poisoning race. Whether a
        receipt answers THIS request must be decided before the
        exchange lock is released. Decided after, the comparison reads
        a counter a concurrent proposer has already advanced: a
        definitely-committed proposal is reported unknown, and the
        poison kills the other caller's genuinely in-flight one.

        Single-threaded and structural on purpose - a timing test can
        pass thousands of runs without ever opening the window."""
        with self.session(mode="row_echo") as s:
            held = []
            descriptor = envelopes.BatchReceipt.__dict__["from_json"]
            original = envelopes.BatchReceipt.from_json

            def watching(payload):
                held.append(s._lock.locked())
                return original(payload)

            envelopes.BatchReceipt.from_json = staticmethod(watching)
            self.addCleanup(setattr, envelopes.BatchReceipt, "from_json", descriptor)
            s.propose("t", "a", {})
            self.assertEqual(
                held,
                [True],
                "the receipt was decoded after the exchange lock was released",
            )

    def test_concurrent_proposals_each_get_their_own_receipt(self):
        """The race as a caller meets it: four proposers, each of whom
        must see its own committed outcome and leave the session
        healthy. The companion to the structural test above - real but
        not the proof, since a passing run does not mean the window is
        shut."""
        with self.session(mode="row_echo") as s:
            outcomes, errors = [], []

            def propose():
                try:
                    outcomes.append(s.propose("t", "a", {}))
                except Exception as exc:  # noqa: BLE001 - the test collects
                    errors.append(exc)

            threads = [threading.Thread(target=propose) for _ in range(4)]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            self.assertEqual(errors, [])
            self.assertEqual(len(outcomes), 4)
            self.assertTrue(all(isinstance(o, envelopes.Committed) for o in outcomes))
            self.assertIsNone(s._poisoned)

    def test_the_stderr_tail_is_read_under_its_own_lock(self):
        """The tail is appended by the drain thread and read by error
        paths. Read without the lock, the join can hit a deque the
        drain thread is mutating and raise - so the crash replaces the
        diagnostic it was written to carry, exactly when something has
        already gone wrong."""
        s = self.session(mode="stderr_flood")
        self.addCleanup(s.close)
        taken = []
        real = s._transport._stderr_lock

        class Watching:
            def __enter__(self):
                taken.append(True)
                return real.__enter__()

            def __exit__(self, *exc_info):
                return real.__exit__(*exc_info)

        s._transport._stderr_lock = Watching()
        s._transport.diagnostic()
        self.assertTrue(taken, "diagnostic read the tail without taking its lock")

    def test_a_malformed_value_inside_a_committed_receipt_is_outcome_unknown(self):
        """The receipt frames correctly but carries a value tag this
        client does not know. The proposal was submitted, so the only
        honest answer is UNDECIDED - and the contract has demonstrably
        drifted, so the session must not serve another request."""
        with self.session(mode="bad_tag_in_receipt") as s:
            with self.assertRaises(MorphologOutcomeUnknown):
                s.propose("t", "a", {})
            self.assertIsNotNone(s._poisoned)

    def test_a_commit_without_the_rows_it_was_asked_for_is_outcome_unknown(self):
        """The runtime did not do what it was asked, so it is not the one
        this client was made for, and its commit is not taken on trust."""
        with self.session() as s:
            with self.assertRaises(MorphologOutcomeUnknown):
                s.propose("open_account", "teller", {}, returning=[("Total", {"account": "a"})])
            self.assertIsNotNone(s._poisoned)
        self.assertEqual(
            json.loads(self.recorded()[0])["return"],
            [{"derived": "Total", "where": {"account": "a"}}],
        )

    def test_a_returned_entry_is_rows_or_an_error_and_never_both(self):
        error = {"code": "kernel_error", "kind": "arith_out_of_range", "error": "too large"}
        self.assertEqual(envelopes._returned({"rows": []}), envelopes.ReturnedRows([]))
        self.assertEqual(envelopes._returned({"error": error}).kind, "arith_out_of_range")
        for broken in ({}, {"rows": [], "error": error}, {"error": {**error, "kind": "new"}}):
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes._returned(broken)

    def test_a_well_keyed_receipt_with_a_wrong_value_poisons_and_is_outcome_unknown(self):
        """Right keys, wrong type: the receipt is not understood, so the
        proposal is undecided, and the session takes nothing further from
        the stream."""
        with self.session(mode="wrong_value_in_receipt") as s:
            with self.assertRaises(MorphologOutcomeUnknown):
                s.propose("t", "a", {})
            self.assertIsNotNone(s._poisoned)
            with self.assertRaises(MorphologError):
                s.propose("t", "a", {})

    def test_a_malformed_value_inside_a_read_row_poisons_but_stays_operational(self):
        """The same drift on a read: nothing was submitted, so it is a
        plain operational failure - and still fatal to the session."""
        with self.session(mode="bad_tag_in_row") as s:
            with self.assertRaises(MorphologError) as caught:
                s.claims()
            self.assertNotIsInstance(caught.exception, MorphologOutcomeUnknown)
            self.assertIsNotNone(s._poisoned)

    def test_a_malformed_row_in_an_error_receipt_is_outcome_unknown(self):
        """A coded error whose own fields do not parse is drift too,
        and it arrives in answer to a submitted proposal."""
        with self.session(mode="bad_row_in_error") as s:
            with self.assertRaises(MorphologOutcomeUnknown):
                s.propose("t", "a", {})
            self.assertIsNotNone(s._poisoned)

    @unittest.skipUnless(os.name == "posix", "needs POSIX signal semantics")
    def test_reaping_a_child_that_ignores_eof_and_sigterm_stays_inside_its_budget(self):
        """`timeout` bounds the response wait; shutdown has its own
        ceiling. The child here ignores EOF and then SIGTERM, so only
        the kill escalation ends it - the sequence that used to stack a
        full wait per stage. Staged shares of one deadline keep the
        whole reaping inside one budget. (Nothing can ignore SIGKILL,
        so that is where the escalation stops.)"""
        from python_client.session import _SHUTDOWN_BUDGET

        s = self.session(mode="ignore_eof_and_sigterm")
        started = time.monotonic()
        s.close()
        elapsed = time.monotonic() - started
        self.assertIsNotNone(s.process.poll())
        self.assertLess(
            elapsed,
            _SHUTDOWN_BUDGET + 2.0,
            f"shutdown took {elapsed:.1f}s against a {_SHUTDOWN_BUDGET}s budget",
        )

    def test_close_sends_eof_and_reaps_the_child(self):
        s = self.session()
        s.close()
        self.assertEqual(s.process.poll(), 0)
        with self.assertRaises(MorphologError):
            s.claims()

    def test_a_child_that_ignores_eof_is_terminated(self):
        s = self.session(mode="ignore_eof")
        s.close()
        self.assertIsNotNone(s.process.poll())

    def test_stderr_flooding_cannot_deadlock_the_conversation(self):
        with self.session(mode="stderr_flood", timeout=30.0) as s:
            self.assertEqual(s.claims(), [])


class Startup(SessionHarness):
    def test_startup_failure_surfaces_redacted_stderr(self):
        self.env("no_ready")
        with self.assertRaises(MorphologError) as err:
            Session("rules.morph", "postgres://user:secret@db/prod", binary=self.binary)
        self.assertNotIn("secret", str(err.exception))
        self.assertIn("<redacted>", str(err.exception))

    def test_a_startup_failure_waits_for_the_last_of_stderr(self):
        """Stdout and stderr have a reader each, so stdout can close
        before stderr has been read. Here the stderr reader starts only
        once the transport is being shut down: a message built before
        that would be empty."""
        shutting_down = threading.Event()
        shutdowns = []
        drain, shutdown = _Child._drain_stderr, _Child.shutdown

        def late_drain(child):
            self.assertTrue(shutting_down.wait(timeout=10.0))
            drain(child)

        def signalled_shutdown(child):
            shutting_down.set()
            shutdowns.append(child)
            shutdown(child)

        self.env("no_ready")
        with (
            mock.patch.object(_Child, "_drain_stderr", late_drain),
            mock.patch.object(_Child, "shutdown", signalled_shutdown),
            self.assertRaises(MorphologError) as err,
        ):
            Session("rules.morph", "postgres://user:secret@db/prod", binary=self.binary)
        self.assertIn("cannot connect: <redacted>", str(err.exception))
        self.assertNotIsInstance(err.exception, MorphologOutcomeUnknown)
        self.assertEqual(len(shutdowns), 1, "the transport is ended once")

    def test_startup_timeout_is_operational(self):
        self.env("never_ready")
        with self.assertRaises(MorphologError):
            Session(
                "rules.morph",
                "postgres://u:p@db/x",
                binary=self.binary,
                timeout=0.3,
            )

    def test_a_protocol_this_client_does_not_speak_refuses(self):
        self.env("bad_protocol")
        with self.assertRaises(MorphologError) as err:
            Session("rules.morph", "postgres://u:p@db/x", binary=self.binary)
        self.assertIn("protocol", str(err.exception))

    def test_a_session_of_another_version_refuses_at_open_before_any_request(self):
        os.environ["SESSION_STUB_VERSION"] = "9.9.9"
        self.addCleanup(os.environ.pop, "SESSION_STUB_VERSION", None)
        with self.assertRaises(MorphologError) as err:
            self.session(mode="echo_committed", expected_version="0.0.0")
        self.assertIn("9.9.9", str(err.exception))
        self.assertIn("0.0.0", str(err.exception))
        self.assertIn("MORPHOLOG_BIN", str(err.exception))
        self.assertEqual(self.recorded(), [], "no request reached the child")

    def test_a_matching_version_opens(self):
        with self.session(expected_version="0.0.0") as s:
            self.assertEqual(s.ready.morpholog_version, "0.0.0")

    def test_the_version_is_diagnosed_before_protocol_and_envelope_drift(self):
        # Another protocol and a field this client does not know, from a
        # binary of another version: the version is the reason.
        with self.assertRaises(MorphologError) as err:
            self.session(mode="skewed_everything", expected_version="0.0.0")
        self.assertIn("9.9.9", str(err.exception))
        self.assertNotIn("protocol", str(err.exception))
        self.assertNotIn("unknown key", str(err.exception))

    def test_strictness_holds_once_the_versions_agree(self):
        with self.assertRaises(MorphologError) as err:
            self.session(mode="novel_ready_field", expected_version="0.0.0")
        self.assertIn("unknown key", str(err.exception))

    def test_a_ready_line_without_a_version_is_malformed_not_an_old_binary(self):
        # Every session has stated its version, so a ready line without one
        # is not evidence of any version: the strict parse refuses it.
        with self.assertRaises(MorphologError) as err:
            self.session(mode="ready_without_version", expected_version="0.0.0")
        self.assertIn("malformed session ready line", str(err.exception))
        self.assertIn("morpholog_version", str(err.exception))

    def test_an_unpinned_session_ignores_the_version(self):
        os.environ["SESSION_STUB_VERSION"] = "9.9.9"
        self.addCleanup(os.environ.pop, "SESSION_STUB_VERSION", None)
        with self.session(mode="echo_committed") as s:
            self.assertEqual(s.ready.morpholog_version, "9.9.9")

    def test_an_unexpected_model_hash_refuses_to_open(self):
        with self.assertRaises(MorphologError) as err:
            self.session(expected_model_hash="sha256:" + "f" * 64)
        self.assertIn("expected", str(err.exception))

    def test_the_connection_string_travels_in_env_not_argv(self):
        with self.session(mode="slow_echo") as s:
            s.claims()
        argv, has_url = self.stub_meta()
        self.assertTrue(has_url, "DATABASE_URL must reach the child's environment")
        for arg in argv:
            self.assertNotIn("secret", arg)

    def test_a_missing_binary_is_a_clean_operational_error(self):
        with self.assertRaises(MorphologError):
            Session("rules.morph", "postgres://u:p@db/x", binary="/nonexistent/morpholog")


class Encoding(SessionHarness):
    def test_non_ascii_values_round_trip_under_utf8(self):
        with self.session(mode="echo_committed") as s:
            outcome = s.propose("t", "café", {"note": "élève"})
            self.assertEqual(outcome.actor, "café")
        recorded = self.recorded()
        self.assertIn("élève", recorded[0])


if __name__ == "__main__":
    unittest.main()
