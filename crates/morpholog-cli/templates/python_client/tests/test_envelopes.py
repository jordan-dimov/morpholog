"""The envelope models against the SAME golden files the Rust contract
test pins byte-equal to the binary's real serialization - one sample
set holding the binary, result.json, and this client together."""

import dataclasses
import json
import unittest
from datetime import date, datetime, timezone
from decimal import Decimal
from fractions import Fraction

from _support import GOLDEN_DIR, TEMPLATES_DIR, golden

from python_client import envelopes, values



class RunOutcomes(unittest.TestCase):
    def test_committed_decodes_every_value_kind(self):
        outcome = envelopes.parse_run_outcome(golden("committed.json"))
        self.assertIsInstance(outcome, envelopes.Committed)
        self.assertEqual(outcome.actor, "alex")
        self.assertEqual(
            outcome.asserted_claims[0].args,
            [
                "acct_1",
                Decimal("100.50"),
                True,
                date(2026, 6, 1),
                datetime(2026, 6, 1, 12, 0, 0, tzinfo=timezone.utc),
                values.Duration.from_iso("PT6H"),
                values.Quantity(Decimal("25000"), "USD"),
                ["nested"],
            ],
        )
        self.assertEqual(outcome.emitted_intents[0].name, "AccountOpened")

    def test_a_committed_receipt_carries_its_draws_and_its_count_or_is_refused(self):
        draws = [
            "01900000-0000-7000-8000-00000000000a",
            "01900000-0000-7000-8000-00000000000b",
        ]
        single = envelopes.parse_run_outcome(golden("committed.json"))
        self.assertEqual((single.drawn_subjects, single.new_claims), (draws, 1))
        atomic = envelopes.parse_atomic_outcome(golden("transact_committed.json"))
        self.assertEqual([a.outcome.drawn_subjects for a in atomic.acts], [draws, []])
        self.assertEqual([a.outcome.new_claims for a in atomic.acts], [1, 0])
        row = envelopes.BatchReceipt.from_json(golden("batch_committed_receipt.json"))
        self.assertEqual((row.outcome.drawn_subjects, row.outcome.new_claims), (draws, 1))

        # A binary without the field is drift, never an empty list or a zero.
        for field in ("drawn_subjects", "new_claims"):
            single = golden("committed.json")
            del single[field]
            atomic = golden("transact_committed.json")
            del atomic["acts"][0][field]
            row = golden("batch_committed_receipt.json")
            del row[field]
            for parse, without in (
                (envelopes.parse_run_outcome, single),
                (envelopes.parse_atomic_outcome, atomic),
                (envelopes.BatchReceipt.from_json, row),
            ):
                with self.assertRaisesRegex(envelopes.EnvelopeError, field):
                    parse(without)

    def test_to_json_prints_every_decoded_value_kind_exactly(self):
        outcome = envelopes.parse_run_outcome(golden("committed.json"))
        printed = json.loads(envelopes.to_json(outcome))
        self.assertEqual(
            printed["asserted_claims"][0]["args"],
            [
                "acct_1",
                "100.50",
                True,
                "2026-06-01",
                "2026-06-01T12:00:00Z",
                "PT6H",
                {"amount": "25000", "unit": "USD"},
                ["nested"],
            ],
        )
        refused = envelopes.parse_run_outcome(golden("rejected_gate_with_compared.json"))
        printed = json.loads(envelopes.to_json(refused))
        self.assertEqual(printed["compared"], {"op": "<=", "left": "152000", "right": "97911.8"})
        nested = envelopes.WitnessBinding.from_json(
            {
                "var": "legs",
                "value": {
                    "type": "collection",
                    "value": [
                        {"type": "quantity", "value": {"amount": "0.10", "unit": "MW"}},
                        {
                            "type": "collection",
                            "value": [
                                {"type": "date", "value": "2026-06-01"},
                                {"type": "decimal", "value": "-3.5"},
                            ],
                        },
                    ],
                },
            }
        )
        self.assertEqual(
            json.loads(envelopes.to_json(nested)),
            {
                "var": "legs",
                "value": [{"amount": "0.10", "unit": "MW"}, ["2026-06-01", "-3.5"]],
                "index": None,
            },
        )

    def test_a_refusal_carries_the_values_the_rule_was_reading(self):
        # The point of a structured witness: read the offending value,
        # never parse it out of the reason string.
        outcome = envelopes.parse_run_outcome(golden("rejected_with_witness.json"))
        self.assertEqual([w.var for w in outcome.witness], ["account", "exposure"])
        self.assertEqual(outcome.witness[0].value, "acct_1")
        self.assertEqual(outcome.witness[1].value, Decimal("105.50"))

    def test_a_refusal_in_a_loop_carries_the_items_place(self):
        [item] = envelopes.parse_run_outcome(golden("rejected_gate_in_a_loop.json")).witness
        self.assertEqual((item.var, item.value, item.index), ("doc", "inv_4", 3))
        plain = envelopes.parse_run_outcome(golden("rejected_with_witness.json"))
        self.assertIsNone(plain.witness[0].index)

    def test_a_refusal_carries_the_two_values_its_comparison_compared(self):
        # The figures, not the formula: an embedder prints these and never
        # reproduces the rule's arithmetic.
        outcome = envelopes.parse_run_outcome(golden("rejected_gate_with_compared.json"))
        self.assertEqual(outcome.compared.op, "<=")
        self.assertEqual(outcome.compared.left, Decimal("152000"))
        self.assertEqual(outcome.compared.right, Decimal("97911.8"))
        self.assertEqual([w.var for w in outcome.witness], ["doc", "limit"])
        plain = envelopes.parse_run_outcome(golden("rejected_with_witness.json"))
        self.assertIsNone(plain.compared)
        row = envelopes.RejectionRow.from_json(golden("rejection_row_gate_with_compared.json"))
        self.assertEqual(row.compared.left, Decimal("152000"))

    def test_a_refusal_reports_a_number_no_decimal_holds_exactly(self):
        outcome = envelopes.parse_run_outcome(golden("rejected_gate_with_fraction.json"))
        third = values.Exact(Fraction(20, 3))
        self.assertEqual(outcome.compared.left, third)
        self.assertEqual(outcome.compared.right, Decimal("10"))
        self.assertEqual(outcome.witness[0].value, third)
        printed = json.loads(envelopes.to_json(outcome))
        self.assertEqual(printed["compared"]["left"], {"value": "20/3", "unit": None})
        past = str(2**96)
        for good, want in (
            ({"numerator": "1", "denominator": "3"}, Fraction(1, 3)),
            ({"numerator": past, "denominator": "1"}, Fraction(2**96)),
            ({"numerator": "1", "denominator": str(10**29)}, Fraction(1, 10**29)),
            ({"numerator": str(2**4096 - 1), "denominator": "1"}, Fraction(2**4096 - 1)),
        ):
            payload = golden("rejected_gate_with_fraction.json")
            payload["compared"]["left"]["value"] = good
            left = envelopes.parse_run_outcome(payload).compared.left
            self.assertEqual(left, values.Exact(want), msg=good)
        for bad in (
            {"numerator": "40", "denominator": "6"},
            {"numerator": "2", "denominator": "6"},
            {"numerator": "20", "denominator": "1"},
            {"numerator": "1", "denominator": "1"},
            {"numerator": "1", "denominator": "2"},
            {"numerator": str(2**96 - 1), "denominator": "1"},
            {"numerator": "0", "denominator": "3"},
            {"numerator": "20", "denominator": "0"},
            {"numerator": "20", "denominator": "-3"},
            {"numerator": str(2**4096), "denominator": "1"},
            {"numerator": "1", "denominator": str(3 * 2**4095)},
            {"numerator": "20", "denominator": "3", "scale": "2"},
        ):
            payload = golden("rejected_gate_with_fraction.json")
            payload["compared"]["left"]["value"] = bad
            with self.assertRaises(envelopes.EnvelopeError, msg=bad):
                envelopes.parse_run_outcome(payload)

    def test_an_integer_past_the_decimal_range_is_reported_over_one(self):
        row = envelopes.RejectionRow.from_json(golden("rejection_row_past_the_decimal_range.json"))
        past = Fraction(79228162514264337593543950336)
        self.assertEqual(row.compared.left, values.Exact(past))
        self.assertEqual(
            [b.value for b in row.witness],
            [values.Exact(past), values.Exact(-past), values.Exact(past, "t")],
        )

    def test_a_refused_or_carries_each_branchs_values_in_order(self):
        outcome = envelopes.parse_run_outcome(golden("rejected_gate_with_compared_branches.json"))
        self.assertIsNone(outcome.compared)
        self.assertEqual(
            [(c.op, c.left, c.right) for c in outcome.compared_branches],
            [("<=", Decimal("20"), Decimal("10")), ("<", Decimal("30"), Decimal("20"))],
        )
        self.assertEqual(envelopes.parse_run_outcome(golden("rejected.json")).compared_branches, [])
        row = envelopes.RejectionRow.from_json(
            golden("rejection_row_gate_with_compared_branches.json")
        )
        self.assertEqual(len(row.compared_branches), 2)

    def test_a_refusal_carrying_both_compared_and_compared_branches_is_refused(self):
        payload = golden("rejected_gate_with_compared_branches.json")
        payload["compared"] = payload["compared_branches"][0]
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.parse_run_outcome(payload)

    def test_a_refusal_names_the_rule_that_refused(self):
        # The stable identifier, and the whole reason it exists: `reason` is
        # prose that any rewording changes, so a test that holds it breaks
        # for the wrong reason. `rule` does not move.
        outcome = envelopes.parse_run_outcome(golden("rejected.json"))
        self.assertEqual(outcome.rule, "no_flagged_accounts")

    def test_a_named_gates_refusal_names_the_parameters_it_reads(self):
        refused = envelopes.parse_run_outcome(
            golden("rejected_gate_with_related_parameters.json")
        )
        assert isinstance(refused, envelopes.Rejected)
        self.assertEqual(refused.related_parameters, ["doc", "amount"])
        atomic = envelopes.parse_atomic_outcome(
            golden("transact_rejected_with_related_parameters.json")
        )
        assert isinstance(atomic, envelopes.AtomicRejected)
        self.assertEqual(atomic.related_parameters, ["doc", "amount"])
        invariant = envelopes.parse_run_outcome(golden("rejected.json"))
        assert isinstance(invariant, envelopes.Rejected)
        self.assertIsNone(invariant.related_parameters)

    def test_rejected_with_and_without_explanation(self):
        bare = envelopes.parse_run_outcome(golden("rejected.json"))
        self.assertIsInstance(bare, envelopes.Rejected)
        self.assertIsNone(bare.explanation)
        # The JSON omits `witness` entirely here - that is what keeps
        # pre-witness envelopes byte-identical - and the parsed model
        # presents it as an empty list, so callers never branch on absence.
        self.assertNotIn("witness", golden("rejected.json"))
        self.assertEqual(bare.witness, [])
        explained = envelopes.parse_run_outcome(golden("rejected_with_explanation.json"))
        self.assertIsInstance(
            explained.explanation.rejection, envelopes.InvariantRejection
        )
        self.assertEqual(explained.witness, [])

    def test_explanation_and_witness_arrive_together(self):
        # --explain-on-reject is the path an operator diagnosing a refusal
        # reaches for, so it must carry both: the why and the values.
        both = envelopes.parse_run_outcome(
            golden("rejected_with_explanation_and_witness.json")
        )
        self.assertIsInstance(both.explanation.rejection, envelopes.InvariantRejection)
        self.assertEqual([w.var for w in both.witness], ["account", "exposure"])
        self.assertEqual(both.witness[1].value, Decimal("105.50"))

    def test_traced_envelopes(self):
        committed = envelopes.TracedEnvelope.from_json(golden("traced_committed.json"))
        self.assertIsInstance(committed.result, envelopes.Committed)
        errored = envelopes.TracedEnvelope.from_json(golden("traced_errored.json"))
        self.assertIsInstance(errored.result, envelopes.Errored)
        # A kernel error is coded like every other known non-commit, and
        # keeps its trace.
        self.assertEqual(errored.result.code, "kernel_error")
        self.assertTrue(errored.trace)

    def test_a_preflight_error_parses_and_its_codes_are_the_schema_s(self):
        error = envelopes.PreflightError.from_json(golden("preflight_error_not_initialised.json"))
        self.assertEqual(error.code, "not_initialised")
        schema = json.loads(
            (GOLDEN_DIR.parents[2] / "src" / "schemas" / "result.json").read_text()
        )
        self.assertEqual(envelopes.PREFLIGHT_CODES, set(schema["$defs"]["preflight_code"]["enum"]))
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.PreflightError.from_json({**golden("preflight_error_not_initialised.json"), "code": "other"})

    def test_a_one_shot_error_object_parses_and_its_codes_are_the_schema_s(self):
        error = envelopes.RequestError.from_json(golden("propose_error_not_committed.json"))
        self.assertEqual(error.code, "not_committed")
        schema = json.loads(
            (GOLDEN_DIR.parents[2] / "src" / "schemas" / "result.json").read_text()
        )
        published = set(schema["$defs"]["propose_error_code"]["enum"])
        self.assertEqual(envelopes.PROPOSE_ERROR_CODES, published)
        self.assertEqual(
            envelopes.NOTHING_RECORDED_CODES, published - {"commit_outcome_unknown"}
        )
        self.assertEqual(
            envelopes.SESSION_ERROR_CODES, set(schema["$defs"]["error_code"]["enum"])
        )
        self.assertEqual(
            envelopes.KERNEL_ERROR_KINDS, set(schema["$defs"]["kernel_error_kind"]["enum"])
        )

    def test_a_kernel_error_names_its_kind_and_no_other_code_does(self):
        error = envelopes.RequestError.from_json(golden("propose_error_kernel_error.json"))
        self.assertEqual((error.code, error.kind), ("kernel_error", "claim_kind_mismatch"))
        receipt = envelopes.BatchReceipt.from_json(golden("batch_error_receipt_kernel_error.json"))
        self.assertEqual(receipt.outcome.kind, "arith_out_of_range")
        plain = envelopes.RequestError.from_json(golden("propose_error_not_committed.json"))
        self.assertIsNone(plain.kind)
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.RequestError.from_json(
                dict(golden("propose_error_kernel_error.json"), kind="no_such_kind")
            )

    def test_a_kernel_error_without_a_kind_is_refused(self):
        payload = dict(golden("propose_error_kernel_error.json"))
        del payload["kind"]
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.RequestError.from_json(payload)
        receipt = dict(golden("batch_error_receipt_kernel_error.json"))
        del receipt["kind"]
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.BatchReceipt.from_json(receipt)

    def test_another_code_carrying_a_kind_is_refused(self):
        payload = dict(golden("propose_error_not_committed.json"), kind="arith_out_of_range")
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.RequestError.from_json(payload)
        receipt = dict(golden("session_error_receipt.json"), kind="arith_out_of_range")
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.SessionErrorReceipt.from_json(receipt)

    def test_invalid_arguments_names_its_parameter_when_it_can(self):
        named = [
            envelopes.RequestError.from_json(golden("propose_error_invalid_arguments.json")),
            envelopes.SessionErrorReceipt.from_json(
                golden("session_error_receipt_invalid_arguments.json")
            ),
            envelopes.BatchReceipt.from_json(
                golden("batch_error_receipt_invalid_arguments.json")
            ).outcome,
        ]
        self.assertEqual([e.parameter for e in named], ["quantity"] * 3)
        unnamed = [
            envelopes.RequestError.from_json(
                golden("propose_error_invalid_arguments_unnamed.json")
            ),
            envelopes.SessionErrorReceipt.from_json(
                golden("session_error_receipt_invalid_arguments_unnamed.json")
            ),
            envelopes.BatchReceipt.from_json(
                golden("batch_error_receipt_invalid_arguments_unnamed.json")
            ).outcome,
        ]
        self.assertEqual([(e.code, e.parameter) for e in unnamed], [("invalid_arguments", None)] * 3)

    def test_another_code_naming_a_parameter_is_refused(self):
        payload = dict(golden("propose_error_not_committed.json"), parameter="quantity")
        with self.assertRaisesRegex(envelopes.EnvelopeError, "names no parameter"):
            envelopes.RequestError.from_json(payload)
        receipt = dict(golden("session_error_receipt.json"), parameter="quantity")
        with self.assertRaisesRegex(envelopes.EnvelopeError, "names no parameter"):
            envelopes.SessionErrorReceipt.from_json(receipt)
        row = dict(golden("batch_error_receipt_not_committed.json"), parameter="quantity")
        with self.assertRaisesRegex(envelopes.EnvelopeError, "names no parameter"):
            envelopes.BatchReceipt.from_json(row)

    def test_the_hand_written_recipe_lists_the_same_codes(self):
        # The subprocess recipe in the embedder guide carries its own copy
        # of the list; it must not drift from the client's.
        intro = (GOLDEN_DIR.parents[4] / "docs" / "embedder-integration.md").read_text()
        start = intro.index("NOTHING_RECORDED = {")
        literal = intro[start + len("NOTHING_RECORDED = ") : intro.index("}", start) + 1]
        self.assertEqual(eval(literal), set(envelopes.NOTHING_RECORDED_CODES))

    def test_a_traced_error_with_another_code_is_drift(self):
        payload = dict(golden("traced_errored.json")["result"], code="not_committed")
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.Errored.from_json(payload)

    def test_a_trace_is_typed_steps_not_raw_dicts(self):
        # The trace used to arrive as list[object] - a pinned wrapper around
        # an unpinned payload, so an embedder reading a step was parsing
        # ad-hoc JSON with no floor under it.
        traced = envelopes.TracedEnvelope.from_json(golden("traced_committed.json"))
        kinds = [type(step).__name__ for step in traced.trace]
        self.assertIn("RequireStep", kinds)
        self.assertIn("ForStep", kinds)

        gate = next(s for s in traced.trace if isinstance(s, envelopes.RequireStep))
        # The stable identifier and the outcome, both read as attributes.
        self.assertEqual(gate.name, "not_yet_approved")
        self.assertIsInstance(gate.outcome, envelopes.RequireHeld)

        lookup = next(s for s in traced.trace if isinstance(s, envelopes.BindStep))
        self.assertIsInstance(lookup.outcome, envelopes.BindBound)
        # Bindings decode to values, and share the witness shape rather
        # than being positional pairs.
        self.assertEqual(lookup.outcome.bindings[0].var, "account")
        self.assertEqual(lookup.outcome.bindings[0].value, "acct_1")

        # A `for` carries a sub-trace per item, recursively typed.
        loop = next(s for s in traced.trace if isinstance(s, envelopes.ForStep))
        self.assertEqual(loop.binding, "item")
        self.assertIsInstance(loop.iterations[0].trace[0], envelopes.AssertStep)

        # A `for` over a pattern carries the claim each iteration ran for.
        each = next(s for s in traced.trace if isinstance(s, envelopes.ForEachStep))
        self.assertEqual(each.predicate, "Note")
        self.assertEqual(each.iterations[0].claim.predicate, "Note")
        self.assertIsInstance(each.iterations[0].trace[0], envelopes.AssertStep)

        # An `if` says which branch ran and carries that branch's steps.
        branch = next(s for s in traced.trace if isinstance(s, envelopes.IfStep))
        self.assertEqual(branch.expression, "Draft(account)")
        self.assertTrue(branch.taken)
        self.assertIsInstance(branch.trace[0], envelopes.LetStep)

    def test_every_traced_golden_parses_and_covers_every_arm(self):
        # The client-side mirror of the binary's arm-coverage gate. Parsing
        # only the happy-path trace would leave the parsers for the other
        # arms unproven, which is how four of them shipped unexercised.
        from _support import GOLDEN_DIR

        step_types, outcome_types = set(), set()
        for path in sorted(GOLDEN_DIR.glob("traced_*.json")):
            with path.open() as fh:
                traced = envelopes.TracedEnvelope.from_json(json.load(fh))

            def walk(steps):
                for step in steps:
                    step_types.add(type(step).__name__)
                    outcome = getattr(step, "outcome", None)
                    if outcome is not None:
                        outcome_types.add(type(outcome).__name__)
                    for it in getattr(step, "iterations", []):
                        walk(it.trace)
                    walk(getattr(step, "trace", []))

            walk(traced.trace)

        self.assertEqual(
            step_types,
            {
                "RequireStep",
                "BindStep",
                "LetStep",
                "LetNewSubjectStep",
                "AssertStep",
                "RetractStep",
                "EmitStep",
                "ForStep",
                "ForEachStep",
                "IfStep",
                "InvariantCheckStep",
            },
        )
        self.assertEqual(
            outcome_types,
            {"RequireHeld", "RequireRejected", "BindBound", "BindNoMatch", "BindMultipleMatches"},
        )

    def test_a_refusing_trace_names_the_lookup_that_failed(self):
        traced = envelopes.TracedEnvelope.from_json(golden("traced_rejected_at_bind.json"))
        step = traced.trace[-1]
        self.assertIsInstance(step, envelopes.BindStep)
        self.assertEqual(step.name, "the_account")
        self.assertIsInstance(step.outcome, envelopes.BindNoMatch)
        self.assertEqual(step.outcome.directly_missing_claims[0].predicate, "Account")

    def test_a_refused_gate_carries_its_reason_and_name(self):
        traced = envelopes.TracedEnvelope.from_json(golden("traced_rejected_at_gate.json"))
        gate = next(s for s in traced.trace if isinstance(s, envelopes.RequireStep))
        self.assertEqual(gate.name, "not_yet_approved")
        self.assertIsInstance(gate.outcome, envelopes.RequireRejected)
        self.assertIn("not_yet_approved", gate.outcome.reason)

    def test_a_failed_invariant_check_is_visible_in_the_trace(self):
        traced = envelopes.TracedEnvelope.from_json(golden("traced_rejected.json"))
        check = next(s for s in traced.trace if isinstance(s, envelopes.InvariantCheckStep))
        self.assertFalse(check.held)
        self.assertEqual(check.name, "approved_accounts_are_known")

    def test_an_unknown_trace_step_kind_is_drift(self):
        payload = golden("traced_committed.json")
        payload["trace"][0]["kind"] = "teleport"
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.TracedEnvelope.from_json(payload)


class RejectionLog(unittest.TestCase):
    def test_an_invariant_row_carries_its_witness_decoded(self):
        row = envelopes.RejectionRow.from_json(golden("rejection_row.json"))
        self.assertEqual(row.kind, "invariant")
        self.assertEqual(row.rule, "line_net_is_the_rounded_recompute")
        self.assertEqual(row.invariant_version, 1)
        # Values arrive decoded, not as tagged dicts an embedder must unpack.
        self.assertEqual([w.var for w in row.witness], ["account", "exposure"])
        self.assertEqual(row.witness[1].value, Decimal("105.50"))

    def test_a_gate_row_has_no_version_and_carries_its_witness_when_one_was_captured(self):
        row = envelopes.RejectionRow.from_json(golden("rejection_row_gate.json"))
        self.assertEqual(row.kind, "require")
        # None, not [] - absence means nothing was captured, and an empty
        # list would say the gate was judged under no bindings.
        self.assertIsNone(row.witness)
        self.assertIsNone(row.invariant_version)
        row = envelopes.RejectionRow.from_json(golden("rejection_row_gate_with_witness.json"))
        self.assertEqual(row.kind, "require")
        self.assertEqual([w.var for w in row.witness], ["doc", "limit"])
        self.assertEqual(row.witness[1].value, Decimal("5000"))

    def test_a_version_on_a_gate_row_is_drift(self):
        # A serializer regression that attached an invariant version to a
        # gate refusal used to parse happily; the row is impossible, so it
        # raises.
        payload = golden("rejection_row_gate.json")
        payload.update({"invariant_version": 4})
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.RejectionRow.from_json(payload)


class Migrations(unittest.TestCase):
    def test_a_database_behind_lists_what_is_outstanding(self):
        report = envelopes.MigrationReport.from_json(golden("migration_report_behind.json"))
        self.assertFalse(report.is_current)
        self.assertEqual(report.recorded_version_before, 23)
        self.assertEqual(report.binary_version, 25)
        self.assertEqual(
            [m.name for m in report.pending],
            ["a_migration_after_the_baseline", "another_after_it"],
        )
        self.assertEqual(report.applied, [])

    def test_a_migrated_database_reports_what_it_applied(self):
        report = envelopes.MigrationReport.from_json(golden("migration_report_applied.json"))
        self.assertTrue(report.is_current)
        self.assertEqual([m.version for m in report.applied], [24, 25])
        # The version AFTER, not the one it started at - a report saying
        # "current" and "version 23" at once would be two answers to one
        # question.
        self.assertEqual(report.recorded_version_before, 23)
        self.assertEqual(report.recorded_version_after, 25)

    def test_a_database_ahead_of_the_binary_is_not_current(self):
        # Nothing pending, and emphatically not ready: this build cannot know
        # whether a migration it has never seen still fits.
        report = envelopes.MigrationReport.from_json(golden("migration_report_ahead.json"))
        self.assertEqual(report.pending, [])
        self.assertFalse(report.is_current)
        self.assertEqual([m.version for m in report.unknown], [26])
        self.assertIsNone(report.below_baseline)

    def test_a_database_below_the_baseline_names_the_release_to_upgrade_with(self):
        # Nothing pending, since this binary can apply nothing to it, and
        # not current.
        report = envelopes.MigrationReport.from_json(
            golden("migration_report_below_baseline.json")
        )
        self.assertEqual(report.pending, [])
        self.assertFalse(report.is_current)
        assert report.below_baseline is not None
        self.assertEqual(report.below_baseline.baseline, 28)
        self.assertEqual(report.below_baseline.recorded, 25)
        self.assertEqual(report.below_baseline.upgrade_with, "0.0.24")

    def test_a_database_recording_no_migration_is_below_the_baseline(self):
        report = envelopes.MigrationReport.from_json(
            golden("migration_report_below_baseline_no_record.json")
        )
        self.assertFalse(report.is_current)
        assert report.below_baseline is not None
        self.assertIsNone(report.below_baseline.recorded)
        self.assertEqual(report.recorded_version_before, 0)


class VersionSkew(unittest.TestCase):
    def test_the_hash_report_carries_the_binary_version(self):
        report = envelopes.HashReport.from_json(golden("hash_report.json"))
        self.assertEqual(report.morpholog_version, "0.0.0")
        self.assertIsNone(envelopes.version_skew(golden("hash_report.json"), "0.0.0"))

    def test_another_version_is_named_with_both_sides(self):
        skew = envelopes.version_skew(golden("hash_report.json"), "1.2.3")
        self.assertIn("0.0.0", skew)
        self.assertIn("1.2.3", skew)

    def test_which_binaries_a_client_works_with(self):
        for expected, binary, works in (
            ("0.1.0", "0.1.0", True),
            ("0.1.0", "0.1.12", True),
            ("0.1.3", "0.1.2", False),
            ("0.1.9", "0.1.10", True),
            ("0.1.0", "0.2.0", False),
            ("0.1.0", "1.1.0", False),
            ("0.1.0", "0.0.27", False),
            ("1.4.0", "1.4.1", True),
            # Neither a 0.0 release nor a pre-release promises anything.
            ("0.0.27", "0.0.27", True),
            ("0.0.27", "0.0.28", False),
            ("0.1.0", "0.1.1-rc.1", False),
            ("0.1.0-rc.1", "0.1.0-rc.1", True),
            ("0.1.0-rc.1", "0.1.0", False),
            # Longer than Python will read as a number.
            ("0.1.0", "0.1." + "9" * 5000, False),
        ):
            with self.subTest(expected=expected, binary=binary):
                skew = envelopes.version_skew({"morpholog_version": binary}, expected)
                self.assertEqual(skew is None, works, skew)

    def test_a_deployment_can_ask_for_a_later_binary_and_never_an_earlier_one(self):
        def skew(binary: str, minimum: str) -> str | None:
            return envelopes.version_skew({"morpholog_version": binary}, "0.1.2", minimum)

        self.assertIsNone(skew("0.1.4", "0.1.4"))
        self.assertIn("MORPHOLOG_MIN_VERSION asks for 0.1.4", skew("0.1.3", "0.1.4"))
        self.assertIn("works with 0.1.2 and its later patches", skew("0.1.1", "0.1.0"))
        self.assertIn("works with 0.1.2 and its later patches", skew("0.2.0", "0.2.0"))
        self.assertIn("not a version", skew("0.1.3", "0.1"))

    def test_a_pre_release_comes_before_the_release_it_is_named_for(self):
        def skew(minimum: str) -> str | None:
            binary = "0.1.3-rc.1"
            return envelopes.version_skew({"morpholog_version": binary}, binary, minimum)

        self.assertIsNone(skew("0.1.2"))
        self.assertIn("asks for 0.1.3 or later", skew("0.1.3"))

    def test_only_the_exact_pre_versioned_report_shape_is_recognised_as_old(self):
        # The two-field report every binary before the versioned handshake
        # emitted. It states no version, so it is no version skew; it is the
        # one shape a client names as old rather than as drift.
        legacy = {"hash": "sha256:" + "0" * 64, "program": "envelopes"}
        self.assertIsNone(envelopes.version_skew(legacy, "1.2.3"))
        self.assertTrue(envelopes.predates_versioned_hash(legacy))
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.HashReport.from_json(legacy)
        for other in (
            {"hash": "x"},
            {"hash": "x", "program": "p", "novel": 1},
            golden("hash_report.json"),
            ["x"],
        ):
            self.assertFalse(envelopes.predates_versioned_hash(other), other)

    def test_an_absent_or_unreadable_version_is_no_evidence_of_a_version(self):
        self.assertIsNone(envelopes.version_skew(["x"], "1.2.3"))
        self.assertIsNone(envelopes.version_skew({}, "1.2.3"))
        self.assertIsNone(envelopes.version_skew({"morpholog_version": 7}, "1.2.3"))


class Provisioning(unittest.TestCase):
    def test_an_applied_run_and_its_dry_run_differ_only_in_what_they_did(self):
        applied = envelopes.ProvisionReport.from_json(golden("provision_report_applied.json"))
        planned = envelopes.ProvisionReport.from_json(golden("provision_report_dry_run.json"))
        self.assertTrue(applied.applied)
        self.assertFalse(applied.dry_run)
        self.assertTrue(planned.dry_run)
        self.assertFalse(planned.applied)
        self.assertEqual(applied.indexes, planned.indexes)
        self.assertEqual(
            [i.action for i in applied.indexes], ["create", "satisfied_externally"]
        )
        self.assertFalse(applied.has_conflict)
        self.assertEqual(applied.pruned, [])

    def test_current_means_nothing_is_outstanding(self):
        # The binary holds the same goldens to the same answers.
        self.assertTrue(
            envelopes.ProvisionReport.from_json(golden("provision_report_current.json")).is_current
        )
        for outstanding in ("applied", "dry_run", "conflict", "pruned"):
            report = envelopes.ProvisionReport.from_json(
                golden(f"provision_report_{outstanding}.json")
            )
            self.assertFalse(report.is_current, outstanding)
        # One outstanding action anywhere is enough.
        for field, action in (
            ("indexes", "create"),
            ("indexes", "repair_invalid"),
            ("indexes", "stale"),
            ("indexes", "conflict"),
            ("statistics", "create"),
            ("statistics", "stale"),
            ("statistics", "conflict"),
        ):
            payload = golden("provision_report_current.json")
            payload[field][0]["action"] = action
            self.assertFalse(
                envelopes.ProvisionReport.from_json(payload).is_current, (field, action)
            )

    def test_a_conflict_is_in_the_report(self):
        report = envelopes.ProvisionReport.from_json(golden("provision_report_conflict.json"))
        self.assertTrue(report.has_conflict)
        self.assertFalse(report.applied)
        self.assertFalse(report.dry_run)
        self.assertIn("arguments -> 7", report.indexes[1].detail)

    def test_an_index_names_the_positions_it_covers_in_order(self):
        report = envelopes.ProvisionReport.from_json(golden("provision_report_applied.json"))
        self.assertEqual(report.indexes[0].positions, [0])
        payload = golden("provision_report_applied.json")
        payload["indexes"][0]["positions"] = [2, 0, 1]
        self.assertEqual(
            envelopes.ProvisionReport.from_json(payload).indexes[0].positions, [2, 0, 1]
        )
        for refused in ([], [-1], ["0"], [True], 0):
            payload["indexes"][0]["positions"] = refused
            with self.assertRaises(envelopes.EnvelopeError, msg=repr(refused)):
                envelopes.ProvisionReport.from_json(payload)

    def test_a_conflict_in_the_statistics_alone_is_a_conflict(self):
        payload = golden("provision_report_conflict.json")
        payload["indexes"][1]["action"] = "keep"
        self.assertTrue(envelopes.ProvisionReport.from_json(payload).has_conflict)

    def test_a_pruning_run_names_what_it_dropped_and_what_others_protect(self):
        report = envelopes.ProvisionReport.from_json(golden("provision_report_pruned.json"))
        self.assertEqual([p.program for p in report.programs], ["billing", "ledger"])
        self.assertEqual(
            report.pruned,
            ["morpholog_ci_journalline_1_vk1_456789abcdef", "morpholog_cs_vk1_p1"],
        )
        self.assertEqual(report.positions_unknown_for, ["archive"])
        self.assertEqual(
            [(s.positions, s.action, s.required_by) for s in report.statistics],
            [
                ([0], "keep", ["billing", "ledger", "reporting"]),
                ([0, 1], "keep", ["reporting"]),
                ([1], "stale", []),
                ([2], "keep", ["reporting"]),
                ([3], "keep", []),
            ],
        )
        self.assertEqual(
            [(r.name, r.required_by) for r in report.required_elsewhere],
            [("morpholog_ci_period_2_vk1_cdef01234567", ["reporting"])],
        )
        self.assertEqual(report.indexes[1].required_by, ["billing", "ledger", "reporting"])
        # `reporting` is outside the call: required, with nothing to say why.
        self.assertEqual(
            [(n.program, n.kind, n.name) for n in report.indexes[1].needed_by],
            [("billing", "transformation", "bill_entry"), ("ledger", "invariant", "balanced")],
        )
        self.assertEqual(report.indexes[2].action, "stale")
        self.assertEqual(report.indexes[2].needed_by, [])

    def test_a_statistics_object_lists_its_positions(self):
        payload = golden("provision_report_current.json")
        for change in (
            {"position": 0},
            {"positions": []},
            {"positions": 0},
            {"positions": [True]},
            {"positions": [-1]},
        ):
            entry = {**payload["statistics"][0], **change}
            if "position" in change:
                # As v0.0.25 and before wrote it.
                del entry["positions"]
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.ProvisionReport.from_json({**payload, "statistics": [entry]})

    def test_a_stale_index_is_dropped_only_by_a_run_that_applied_under_prune(self):
        for change in ({"applied": False, "dry_run": True}, {"prune": False}):
            payload = golden("provision_report_pruned.json")
            payload.update(change)
            self.assertEqual(envelopes.ProvisionReport.from_json(payload).pruned, [])

    def test_an_action_this_client_does_not_know_is_drift(self):
        for section in ("indexes", "statistics"):
            payload = golden("provision_report_pruned.json")
            payload[section][0]["action"] = "rebuild"
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.ProvisionReport.from_json(payload)


class Explanations(unittest.TestCase):
    def test_all_four_verdicts(self):
        admissible = envelopes.Explanation.from_json(golden("explanation_admissible.json"))
        self.assertTrue(admissible.admissible)
        gate = envelopes.Explanation.from_json(golden("explanation_gate.json"))
        self.assertIsInstance(gate.rejection, envelopes.GateRejection)
        self.assertEqual(
            gate.rejection.directly_missing_claims[0].candidate_supplier_transformations,
            ["flag_account"],
        )
        invariant = envelopes.Explanation.from_json(golden("explanation_invariant.json"))
        self.assertIsInstance(invariant.rejection, envelopes.InvariantRejection)
        # The dry run names the case the refusal would.
        self.assertEqual([w.var for w in invariant.rejection.witness], ["a"])
        self.assertEqual(invariant.rejection.witness[0].value, "acct_1")
        bare = envelopes.Explanation.from_json(golden("explanation_invariant_no_witness.json"))
        self.assertNotIn("witness", golden("explanation_invariant_no_witness.json")["verdict"]["rejected"])
        self.assertEqual(bare.rejection.witness, [])
        error = envelopes.Explanation.from_json(golden("explanation_error.json"))
        self.assertIsInstance(error.rejection, envelopes.ErrorRejection)

    def test_acts_explained_as_one_decision_end_at_the_refusal(self):
        explained = envelopes.ExplainedActs.from_json(golden("explained_acts.json"))
        self.assertEqual(len(explained.acts), 2)
        self.assertTrue(explained.acts[0].admissible)
        self.assertIsInstance(explained.acts[1].rejection, envelopes.InvariantRejection)
        self.assertFalse(explained.admissible)
        times = {act.transition.decided_at for act in explained.acts}
        self.assertEqual(len(times), 1)
        session = envelopes.ExplainedActs.from_json(golden("explained_acts_session.json"))
        self.assertEqual(session, explained)
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.ExplainedActs.from_json({"acts": []})

    def test_an_answer_covers_every_act_up_to_the_first_refusal_and_no_more(self):
        admitted, refused = golden("explained_acts.json")["acts"]
        for acts, requested, whole in [
            ([admitted] * 5, 5, True),
            ([admitted, admitted, refused], 5, True),
            ([admitted, admitted], 5, False),
            ([admitted] * 6, 5, False),
            ([admitted, refused, admitted], 5, False),
            ([refused, refused], 2, False),
        ]:
            with self.subTest(acts=len(acts), requested=requested, whole=whole):
                if whole:
                    envelopes.ExplainedActs.answering({"acts": acts}, requested)
                else:
                    with self.assertRaises(envelopes.EnvelopeError):
                        envelopes.ExplainedActs.answering({"acts": acts}, requested)

    def test_a_named_gate_names_the_parameters_it_reads(self):
        named = golden("explanation_gate_named.json")
        gate = envelopes.Explanation.from_json(named).rejection
        assert isinstance(gate, envelopes.GateRejection)
        self.assertEqual(gate.related_parameters, ["account_id"])
        # A named gate over the state alone reads none: an empty list,
        # never None, which is the unnamed gate's.
        named["verdict"]["rejected"]["related_parameters"] = []
        gate = envelopes.Explanation.from_json(named).rejection
        assert isinstance(gate, envelopes.GateRejection)
        self.assertEqual(gate.related_parameters, [])
        unnamed = envelopes.Explanation.from_json(golden("explanation_gate.json")).rejection
        assert isinstance(unnamed, envelopes.GateRejection)
        self.assertIsNone(unnamed.related_parameters)
        self.assertEqual((unnamed.also_refused, unnamed.also_refused_cut), ([], False))
        invariant = golden("explanation_invariant.json")
        invariant["verdict"]["rejected"]["related_parameters"] = ["a"]
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.Explanation.from_json(invariant)


    def test_every_failing_gate_is_read(self):
        payload = golden("explanation_gate_also_refused.json")
        gate = envelopes.Explanation.from_json(payload).rejection
        assert isinstance(gate, envelopes.GateRejection)
        self.assertEqual(gate.rule, "amount_positive")
        self.assertEqual([other.gate for other in gate.also_refused], ["Account(account)"])
        self.assertEqual(
            gate.also_refused[0].directly_missing_claims[0].candidate_supplier_transformations,
            ["open"],
        )
        self.assertTrue(gate.also_refused_cut)
        # An entry is one gate: it has no list of its own, and no kind.
        for key, value in [("also_refused", []), ("kind", "gate")]:
            nested = golden("explanation_gate_also_refused.json")
            nested["verdict"]["rejected"]["also_refused"][0][key] = value
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.Explanation.from_json(nested)
        for key, value in [
            ("also_refused", []),
            ("also_refused", payload["verdict"]["rejected"]["also_refused"] * 101),
            ("also_refused_cut", False),
        ]:
            wrong = golden("explanation_gate_also_refused.json")
            wrong["verdict"]["rejected"][key] = value
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.Explanation.from_json(wrong)

    def test_every_broken_case_is_read(self):
        payload = golden("explanation_broken_cases.json")
        rule = envelopes.Explanation.from_json(payload).rejection
        assert isinstance(rule, envelopes.InvariantRejection)
        self.assertEqual(rule.broken_in_all, 2)
        first, second = rule.broken_cases
        # One witness between them: only the case tells them apart.
        self.assertEqual(first.witness, second.witness)
        self.assertEqual(first.witness, rule.witness)
        self.assertEqual([c.case[0].value for c in rule.broken_cases], ["acct_1", "acct_2"])
        listed = payload["verdict"]["rejected"]["broken_cases"]
        for key, value in [
            ("broken_cases", []),
            ("broken_cases", listed * 51),
            ("broken_cases", None),
            ("broken_in_all", None),
            ("broken_in_all", 0),
        ]:
            wrong = golden("explanation_broken_cases.json")
            if value is None:
                del wrong["verdict"]["rejected"][key]
            else:
                wrong["verdict"]["rejected"][key] = value
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.Explanation.from_json(wrong)


class BatchReceipts(unittest.TestCase):
    def test_the_three_receipt_shapes(self):
        committed = envelopes.BatchReceipt.from_json(golden("batch_committed_receipt.json"))
        self.assertEqual(committed.row, 1)
        self.assertIsInstance(committed.outcome, envelopes.Committed)
        rejected = envelopes.BatchReceipt.from_json(golden("batch_rejected_receipt.json"))
        self.assertEqual(rejected.row, 2)
        self.assertIsInstance(rejected.outcome, envelopes.Rejected)
        not_committed = envelopes.BatchReceipt.from_json(
            golden("batch_error_receipt_not_committed.json")
        )
        self.assertIsInstance(not_committed.outcome, envelopes.BatchError)
        self.assertEqual(not_committed.outcome.code, "not_committed")
        error = envelopes.BatchReceipt.from_json(golden("batch_error_receipt.json"))
        self.assertEqual(error.row, 3)
        self.assertIsInstance(error.outcome, envelopes.BatchError)
        self.assertEqual(error.outcome.code, "invalid_request")


class Outbox(unittest.TestCase):
    def test_row_claim_and_updates(self):
        row = envelopes.OutboxRow.from_json(golden("outbox_row.json"))
        self.assertEqual(row.intent_type, "AccountOpened")
        self.assertEqual(row.arguments, ["acct_1"])
        self.assertEqual(
            row.enqueued_at, datetime(2026, 6, 1, 12, 0, 0, tzinfo=timezone.utc)
        )
        self.assertIsNone(row.delivered_at)
        claimed = envelopes.parse_outbox_claim(golden("outbox_claim.json"))
        self.assertEqual(claimed.locked_by, "worker-1")
        self.assertIsNone(envelopes.parse_outbox_claim(golden("outbox_claim_null.json")))
        applied = envelopes.OutboxUpdate.from_json(golden("outbox_update_applied.json"))
        self.assertTrue(applied.applied)
        lost = envelopes.OutboxUpdate.from_json(golden("outbox_update_lease_lost.json"))
        self.assertFalse(lost.applied)


class CheckRoutes(unittest.TestCase):
    def test_a_mixed_plan_names_each_invariant_in_order(self):
        report = envelopes.CheckReport.from_json(golden("check_report_routes.json"))
        self.assertEqual([i.name for i in report.invariants], ["cap", "fuel_is_known"])
        self.assertEqual(report.invariants[0].route, "compiled")
        self.assertIsNone(report.invariants[0].refusal)
        self.assertEqual(report.invariants[1].refusal.kind, "construct")
        self.assertEqual(report.route, "mixed")

    def test_a_programme_in_parts_names_each_finding_s_file(self):
        report = envelopes.CheckReport.from_json(golden("check_report_parts.json"))
        self.assertEqual(report.file, "model/shop.parts")
        self.assertEqual(report.parts[-1], "model/20_stock.morph")
        placed, unplaced = report.diagnostics
        self.assertEqual((placed.file, placed.line), ("model/20_stock.morph", 3))
        self.assertEqual((placed.code, placed.subject.name), ("undeclared", "cap"))
        self.assertIsNone(unplaced.file)
        self.assertIsNone(unplaced.subject)
        one_file = envelopes.CheckReport.from_json(golden("check_report.json"))
        self.assertIsNone(one_file.parts)
        self.assertEqual(one_file.diagnostics[0].file, "model.morph")

    def test_a_diagnostic_s_code_is_open_and_its_keys_are_not(self):
        finding = {"severity": "hint", "code": "from_a_later_release", "message": "m"}
        read = envelopes.Diagnostic.from_json(finding)
        self.assertEqual(read.code, "from_a_later_release")
        # Why a client built before a key existed refuses a report that has it.
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.Diagnostic.from_json({**finding, "a_later_key": 1})

    def test_no_invariants_is_an_empty_plan_and_compiled(self):
        report = envelopes.CheckReport.from_json(golden("check_report_no_invariants.json"))
        self.assertEqual(report.invariants, [])
        self.assertEqual(report.route, "compiled")

    def test_every_invariant_interpreted_is_interpreted(self):
        payload = golden("check_report_routes.json")
        payload["invariants"] = [payload["invariants"][1]]
        self.assertEqual(envelopes.CheckReport.from_json(payload).route, "interpreted")

    def test_a_kind_or_route_this_client_does_not_know_is_drift(self):
        for mutate in (
            lambda p: p["invariants"][1]["refusal"].__setitem__("kind", "novel"),
            lambda p: p["invariants"][0].__setitem__("route", "elsewhere"),
        ):
            payload = golden("check_report_routes.json")
            mutate(payload)
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.CheckReport.from_json(payload)

    def test_a_refusal_belongs_to_an_interpreted_invariant_and_only_to_one(self):
        compiled_with_refusal = golden("check_report_routes.json")
        compiled_with_refusal["invariants"][0]["refusal"] = {"kind": "construct", "message": "m"}
        interpreted_without = golden("check_report_routes.json")
        del interpreted_without["invariants"][1]["refusal"]
        interpreted_null = golden("check_report_routes.json")
        interpreted_null["invariants"][1]["refusal"] = None
        for payload in (compiled_with_refusal, interpreted_without, interpreted_null):
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.CheckReport.from_json(payload)

    def test_cases_are_independent_of_the_route_and_a_reason_belongs_to_whole_only(self):
        report = envelopes.CheckReport.from_json(golden("check_report_cases.json"))
        self.assertEqual(
            [(i.route, i.cases.kind, i.cases.because) for i in report.invariants],
            [
                ("compiled", "bound", None),
                ("compiled", "whole", "`Open` binds no case variable"),
                ("interpreted", "bound", None),
                ("interpreted", "whole", "`or`"),
            ],
        )
        routes = envelopes.CheckReport.from_json(golden("check_report_routes.json"))
        self.assertEqual(routes.invariants[0].cases, envelopes.CheckedCases("bound"))
        self.assertEqual(routes.invariants[1].cases.because, "`or`")
        for mutate in (
            lambda p: p["invariants"][1]["cases"].__delitem__("because"),
            lambda p: p["invariants"][0]["cases"].__setitem__("because", "`or`"),
            lambda p: p["invariants"][0]["cases"].__setitem__("kind", "some"),
            lambda p: p["invariants"][0].__delitem__("cases"),
        ):
            payload = golden("check_report_routes.json")
            mutate(payload)
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.CheckReport.from_json(payload)

    def test_the_client_knows_exactly_the_published_kinds(self):
        schema = json.loads((TEMPLATES_DIR.parent / "src" / "schemas" / "result.json").read_text())
        published = set(schema["$defs"]["check_refusal"]["properties"]["kind"]["enum"])
        self.assertEqual(envelopes._REFUSAL_KINDS, published)

    def test_a_present_plan_is_a_list_never_null(self):
        payload = golden("check_report_no_invariants.json")
        payload["invariants"] = None
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.CheckReport.from_json(payload)


class Reports(unittest.TestCase):
    def test_a_claims_read_names_the_transition_and_old_classes_refuse_it(self):
        (read,) = [envelopes.ClaimRead.from_json(c) for c in golden("claim_reads.json")]
        (named,) = [envelopes.NamedClaimRead.from_json(c) for c in golden("named_claim_reads.json")]
        for row in (read, named):
            self.assertEqual(row.asserted_in, "01900000-0000-7000-8000-000000000001")
        self.assertEqual(named.args["trade"], "trade_1")
        # A client generated before the field decoded claims reads with
        # these; the extra key is drift it must refuse, never drop.
        with self.assertRaisesRegex(envelopes.EnvelopeError, "regenerate"):
            envelopes.ClaimInstance.from_json(golden("claim_reads.json")[0])
        with self.assertRaisesRegex(envelopes.EnvelopeError, "regenerate"):
            envelopes.NamedClaim.from_json(golden("named_claim_reads.json")[0])

    def test_a_read_row_is_a_plain_row_with_asserted_in(self):
        (read,) = [envelopes.ClaimRead.from_json(c) for c in golden("claim_reads.json")]
        (named,) = [envelopes.NamedClaimRead.from_json(c) for c in golden("named_claim_reads.json")]
        self.assertIsInstance(read, envelopes.ClaimInstance)
        self.assertIsInstance(named, envelopes.NamedClaim)
        # Each adds only asserted_in, after the base's fields.
        for base, sub in (
            (envelopes.ClaimInstance, envelopes.ClaimRead),
            (envelopes.NamedClaim, envelopes.NamedClaimRead),
        ):
            names = [f.name for f in dataclasses.fields(sub)]
            self.assertEqual(names, [f.name for f in dataclasses.fields(base)] + ["asserted_in"])
        # Both keep their positional constructors, and equality stays per class.
        self.assertEqual(envelopes.ClaimInstance("P").args, [])
        plain = envelopes.NamedClaim("P", {"x": 1})
        self.assertEqual(envelopes.NamedClaimRead("P", {"x": 1}, "t").args, plain.args)
        self.assertNotEqual(envelopes.NamedClaimRead("P", {"x": 1}, "t"), plain)

    def test_check_hash_init_and_named_claim(self):
        check = envelopes.CheckReport.from_json(golden("check_report.json"))
        self.assertEqual(check.diagnostics[0].line, 19)
        self.assertIsNone(check.invariants, "a failed parse or validation has no plan")
        self.assertIsNone(check.route)
        hashed = envelopes.HashReport.from_json(golden("hash_report.json"))
        self.assertTrue(hashed.hash.startswith("sha256:"))
        init = envelopes.InitReport.from_json(golden("init_report.json"))
        self.assertEqual(init.schema, "morpholog")
        self.assertIsNone(init.least_privilege)
        locked = envelopes.InitReport.from_json(
            golden("init_report_least_privilege.json")
        )
        self.assertEqual(locked.least_privilege.writer_role, "morpholog_writer")
        self.assertEqual(locked.least_privilege.executor_role, "morpholog_executor")
        self.assertTrue(locked.least_privilege.next_steps)
        named = envelopes.NamedClaim.from_json(golden("named_claim.json"))
        # Named-read values stay wire-true; the generated read models
        # parse them by declared kind.
        self.assertEqual(named.args["settled_qty"], "5000")
        self.assertIs(named.args["flagged"], False)


class Guarantees(unittest.TestCase):
    def test_each_guarantee_reads_with_only_the_clauses_it_has(self):
        parsed = envelopes.parse_list(golden("guarantees.json"), envelopes.Guarantee.from_json)
        self.assertEqual(
            [(g.invariant, g.forbids, g.from_clause) for g in parsed],
            [
                ("limit_unique_by_book", None, "predicate Limit, unique by (book)"),
                (
                    "rate_unique_by_desk_from_date",
                    None,
                    "predicate Rate, effective by (desk) on (from_date)",
                ),
                ("position_within_limit", None, None),
                ("nothing_frozen", "exists b: Frozen(b)", None),
            ],
        )
        self.assertEqual(parsed[3].rule, "not (exists b: Frozen(b))")

    def test_a_guarantee_refuses_a_field_it_does_not_know(self):
        payload = golden("guarantees.json")[0]
        payload["version"] = 1
        with self.assertRaisesRegex(envelopes.EnvelopeError, "version"):
            envelopes.Guarantee.from_json(payload)


class Score(unittest.TestCase):
    def test_a_score_report_reads_whole_and_has_no_split_unless_asked(self):
        report = envelopes.ScoreReport.from_json(golden("score_report.json"))
        self.assertEqual(report.score_format_version, 6)
        self.assertEqual(report.transitions_replayed, 1)
        self.assertIsNone(report.split, "absent, not an empty split")
        scored = report.invariants[0]
        self.assertEqual(scored.invariant, "no_flagged")
        self.assertIs(scored.initially_holds, True)
        self.assertEqual(scored.would_refuse, 1)
        self.assertEqual(scored.refused_transitions, ["01900000-0000-7000-8000-000000000001"])

    def test_a_split_report_carries_its_boundary_and_both_slices(self):
        report = envelopes.ScoreReport.from_json(golden("score_report_split.json"))
        split = report.split
        assert split is not None
        self.assertEqual(split.boundary.requested, "2026-06-01T12:00:00Z")
        self.assertEqual(split.boundary.resolved_committed_at.year, 2026)
        self.assertEqual(split.train.invariants[0].would_refuse, 1)
        self.assertEqual(split.test.invariants[0].refused_transitions, [])

    def test_a_score_report_refuses_a_field_it_does_not_know(self):
        payload = golden("score_report.json")
        payload["safe_to_deploy"] = True
        with self.assertRaisesRegex(envelopes.EnvelopeError, "safe_to_deploy"):
            envelopes.ScoreReport.from_json(payload)



class Rehearsal(unittest.TestCase):
    def test_a_rehearsal_report_reads_whole_with_one_row_of_each_class(self):
        report = envelopes.RehearsalReport.from_json(golden("rehearsal_report.json"))
        self.assertEqual(report.contract, "canonical_audit_prefix_v1")
        self.assertEqual(report.transitions_replayed, 5)
        self.assertEqual(report.totals.same, 1)
        self.assertEqual([r.klass for r in report.differences],
                         ["would_reject", "different_delta", "would_error", "unreplayable"])
        refused = report.differences[0]
        self.assertEqual((refused.rule, refused.kind), ("position_within_limit", "invariant"))
        assert refused.witness is not None and refused.compared is not None
        self.assertEqual(refused.compared.op, "<=")
        self.assertEqual(refused.semantics_version, 3)
        differing = report.differences[1]
        assert differing.recorded is not None and differing.candidate is not None
        self.assertEqual(len(differing.recorded.asserted), 2)
        self.assertEqual(len(differing.candidate.asserted), 1)
        self.assertEqual(report.differences[2].error, "division by zero")
        gone = report.differences[3]
        self.assertEqual(gone.because, "no_such_act")
        self.assertIn("vanished", gone.reason or "")
        self.assertEqual(report.totals.unreplayable_because.no_such_act, 1)
        self.assertEqual(report.totals.unreplayable_because.arity, 0)
        self.assertEqual(report.refusals[0].refused_transitions, [refused.transition_id])
        # The refused position stands in the record, and breaks it now.
        broken = report.final_record.broken[0]
        self.assertEqual(broken.rule, "position_within_limit")
        self.assertEqual(report.final_record.not_judged, [])
        # Every row names the programme that admitted it, which is not the
        # candidate's: the refusal is by a rule newer than the row.
        self.assertTrue(all(r.model_hash for r in report.differences))
        self.assertNotEqual(refused.model_hash, report.program_hash)

    def test_an_unreplayable_row_names_a_known_cause(self):
        payload = golden("rehearsal_report.json")
        payload["differences"][3]["because"] = "vibes"
        with self.assertRaisesRegex(envelopes.EnvelopeError, "because"):
            envelopes.RehearsalReport.from_json(payload)
        del payload["differences"][3]["because"]
        with self.assertRaisesRegex(envelopes.EnvelopeError, "because"):
            envelopes.RehearsalReport.from_json(payload)

    def test_a_rehearsal_row_may_predate_its_hash(self):
        payload = golden("rehearsal_report.json")
        del payload["differences"][0]["model_hash"]
        del payload["differences"][0]["semantics_version"]
        row = envelopes.RehearsalReport.from_json(payload).differences[0]
        self.assertIsNone(row.model_hash)
        self.assertIsNone(row.semantics_version)

    def test_a_rehearsal_row_carries_only_its_class_fields(self):
        payload = golden("rehearsal_report.json")
        row = payload["differences"][3]
        row["rule"] = "x"
        with self.assertRaisesRegex(envelopes.EnvelopeError, "rule"):
            envelopes.RehearsalReport.from_json(payload)

    def test_a_rehearsal_report_refuses_a_field_it_does_not_know(self):
        payload = golden("rehearsal_report.json")
        payload["safe_to_deploy"] = True
        with self.assertRaisesRegex(envelopes.EnvelopeError, "safe_to_deploy"):
            envelopes.RehearsalReport.from_json(payload)

class AuditTail(unittest.TestCase):
    def test_the_audit_row_round_trips_the_golden(self):
        row = envelopes.AuditRow.from_json(golden("audit_row.json"))
        self.assertEqual(row.transformation_name, "open_account")
        self.assertEqual(row.actor, "alex")
        self.assertEqual(row.invariant_epoch, 1)
        self.assertEqual(len(row.invariants_checked), 1)
        check = row.invariants_checked[0]
        self.assertEqual(check.name, "account_unique_by_account_id")
        self.assertEqual(check.version, 1)
        # The kitchen-sink claim decodes through the same codecs the
        # run envelopes use - decimals exact, datetimes aware.
        claim = row.asserted_claims[0]
        self.assertEqual(claim.predicate, "EveryKind")
        self.assertEqual(claim.args[1], Decimal("100.50"))
        self.assertEqual(row.emitted_intents[0].name, "AccountOpened")
        self.assertEqual(row.committed_at.year, 2026)
        # A row from before attestation existed carries none.
        self.assertIsNone(row.attestation)

    def test_an_attested_audit_row_carries_its_lineage(self):
        row = envelopes.AuditRow.from_json(golden("audit_row_attested.json"))
        self.assertEqual(row.attestation.mode, "gateway")
        self.assertEqual(row.attestation.authenticated_by, "morpholog_writer")
        # Everything else is the same row.
        self.assertEqual(row.actor, "alex")

    def test_an_unknown_attestation_mode_raises(self):
        # The discriminator is part of the contract: a mode this client
        # does not know is drift, not data.
        payload = golden("audit_row_attested.json")
        payload["attestation"]["mode"] = "signature"
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.AuditRow.from_json(payload)

    def test_the_named_audit_row_round_trips_the_golden(self):
        row = envelopes.AuditRowNamed.from_json(golden("audit_row_named.json"))
        claim = row.asserted_claims[0]
        self.assertEqual(claim.predicate, "Account")
        self.assertEqual(claim.args["account_id"], "acct_1")
        self.assertEqual(row.retracted_claims, [])
        # The asymmetry the contract states: arguments stay
        # positional even in the named tail.
        self.assertEqual(row.arguments, ["acct_1"])

    def test_an_unknown_audit_key_raises(self):
        payload = golden("audit_row.json")
        payload["surprise"] = 1
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.AuditRow.from_json(payload)


class Coverage(unittest.TestCase):
    def test_the_coverage_report_round_trips_the_golden(self):
        report = envelopes.CoverageReport.from_json(golden("coverage_report.json"))
        self.assertEqual(report.transitions_replayed, 2)
        self.assertEqual(report.rejections_replayed, 4)
        fired = report.invariants[0]
        self.assertEqual(fired.verdict, "fired")
        self.assertEqual(fired.first_fired, "t1")
        self.assertEqual(fired.proposals_refused, 0)
        self.assertIsNone(fired.first_refused)
        # The wire field is `from` (the report's name); Python maps it
        # to `from_clause` because `from` is a keyword - the one
        # mapping wrinkle this golden exists to defend.
        self.assertEqual(
            fired.from_clause,
            "predicate CurrentRef, current pointer by (account_id)",
        )
        constrained = next(
            i for i in report.invariants if i.invariant == "no_flagged_accounts"
        )
        self.assertEqual(constrained.verdict, "constrained")
        self.assertEqual(constrained.proposals_refused, 1)
        self.assertEqual(constrained.first_refused, "r1")
        self.assertEqual(constrained.last_refused, "r1")
        self.assertIsNone(constrained.from_clause)
        self.assertFalse(constrained.not_in_programme)
        retired = next(
            i for i in report.invariants if i.invariant == "retired_rule"
        )
        self.assertTrue(retired.not_in_programme)
        unused = next(
            t for t in report.transformations if t.transformation == "open_account"
        )
        self.assertEqual(unused.transitions, 0)
        self.assertEqual(unused.proposals_refused, 1)
        self.assertFalse(unused.not_in_programme)
        drifted = next(
            t for t in report.transformations if t.transformation == "renamed_long_ago"
        )
        self.assertTrue(drifted.not_in_programme)
        flagged = next(
            t for t in report.transformations if t.transformation == "flag_account"
        )
        self.assertEqual(
            [(c.kind, c.rule, c.proposals_refused) for c in flagged.refusals],
            [("bind", "Account(account_id)", 1), ("invariant", "no_flagged_accounts", 1)],
        )
        self.assertEqual(
            sum(c.proposals_refused for c in flagged.refusals), flagged.proposals_refused
        )

    def test_a_report_without_refusal_causes_still_reads(self):
        # What a binary from before the field prints.
        payload = golden("coverage_report.json")
        for usage in payload["transformations"]:
            usage.pop("refusals", None)
        report = envelopes.CoverageReport.from_json(payload)
        self.assertTrue(all(t.refusals == [] for t in report.transformations))

    def test_an_unknown_refusal_cause_key_raises(self):
        payload = golden("coverage_report.json")
        payload["transformations"][0]["refusals"][0]["surprise"] = 1
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.CoverageReport.from_json(payload)


class RefreshSnapshots(unittest.TestCase):
    def test_the_report_round_trips_the_golden(self):
        report = envelopes.RefreshSnapshotsReport.from_json(
            golden("refresh_snapshots_report.json")
        )
        self.assertEqual((report.built, report.kept, report.removed), (2, 12, 1))
        self.assertEqual(report.every, 10000)
        self.assertEqual(report.latest, "01900000-0000-7000-8000-000000000001")

    def test_none_kept_omits_latest(self):
        report = envelopes.RefreshSnapshotsReport.from_json(
            golden("refresh_snapshots_report_none_kept.json")
        )
        self.assertIsNone(report.latest)

    def test_an_interval_of_zero_raises(self):
        payload = golden("refresh_snapshots_report.json")
        payload["every"] = 0
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.RefreshSnapshotsReport.from_json(payload)


class DriftTripwire(unittest.TestCase):
    def test_an_unknown_envelope_key_raises(self):
        payload = golden("rejected.json")
        payload["surprise"] = 1
        with self.assertRaises(envelopes.EnvelopeError) as caught:
            envelopes.parse_run_outcome(payload)
        self.assertIn("regenerate", str(caught.exception))

    def test_a_missing_required_key_raises(self):
        payload = golden("committed.json")
        del payload["transition_id"]
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.parse_run_outcome(payload)


class TamperEvidence(unittest.TestCase):
    def test_verify_report_consistent_and_intact(self):
        report = envelopes.VerifyReport.from_json(golden("verify_report_consistent.json"))
        self.assertIsInstance(report.replay, envelopes.ReplayConsistent)
        self.assertEqual(report.replay.transitions, 2)
        self.assertIsInstance(report.tree, envelopes.TreeIntact)
        self.assertEqual(report.tree.checkpoints, 1)

    def test_verify_report_says_whether_the_lists_match_the_claims(self):
        exact = envelopes.VerifyReport.from_json(golden("verify_report_lists_exact.json"))
        self.assertEqual(exact.lists, envelopes.ListsExact(rows=6))
        self.assertTrue(exact.passes)
        differ = envelopes.VerifyReport.from_json(golden("verify_report_lists_differ.json"))
        placed = envelopes.ListDifference(predicate="Placed", missing=1, extra=0)
        self.assertEqual(differ.lists, envelopes.ListsDiffer(predicates=[placed]))
        self.assertFalse(differ.passes)
        # A record with nothing split says nothing of lists.
        bare = envelopes.VerifyReport.from_json(golden("verify_report_consistent.json"))
        self.assertIsNone(bare.lists)
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.parse_lists_verification({"status": "differ", "predicates": []})

    def test_verify_report_with_views_and_the_views_verdicts(self):
        report = envelopes.VerifyReport.from_json(golden("verify_report_with_views.json"))
        self.assertIsInstance(report.views, envelopes.ViewsIntact)
        self.assertEqual(report.views.views_checked, 4)
        # Without the opt-in leg, the field is simply absent.
        bare = envelopes.VerifyReport.from_json(golden("verify_report_consistent.json"))
        self.assertIsNone(bare.views)

        intact = envelopes.parse_views_verification(golden("views_verification_intact.json"))
        self.assertIsInstance(intact, envelopes.ViewsIntact)
        tampered = envelopes.parse_views_verification(golden("views_verification_tampered.json"))
        self.assertIsInstance(tampered, envelopes.ViewsTampered)
        self.assertEqual(tampered.mismatched, ["trade_captured"])
        self.assertEqual(tampered.missing, ["_morpholog_catalog"])
        unsealed = envelopes.parse_views_verification(golden("views_verification_not_sealed.json"))
        self.assertIsInstance(unsealed, envelopes.ViewsNotSealed)

    def test_a_receipt_and_each_layer_of_its_verification_parse_by_status(self):
        receipt = envelopes.EvaluationReceipt.from_json(golden("evaluation_receipt.json"))
        self.assertEqual(receipt.query, envelopes.ReceiptQuery("derived", "FacilityUtilisation"))
        self.assertEqual(receipt.answer[0].args[1], Decimal("0.4"))
        self.assertEqual(receipt.checkpoint.tree_size, 2)

        def report(name):
            return envelopes.ReceiptVerificationReport.from_json(
                golden(f"receipt_verification_report_{name}.json")
            )

        reproduced = report("reproduced")
        self.assertEqual(
            (reproduced.receipt, reproduced.completeness, reproduced.checkpoint,
             reproduced.program, reproduced.evaluation),
            ("well_formed", "complete", "matches", "matches", "reproduced"),
        )
        self.assertIsInstance(reproduced.evidence.verdict, envelopes.TreeIntact)
        self.assertEqual(report("differs").evaluation, envelopes.AnswerDiffers(1, 0))
        self.assertEqual(report("query_unknown").evaluation, envelopes.QueryUnknown("Wibble"))
        self.assertIsInstance(report("errored").evaluation, envelopes.EvaluationErrored)
        self.assertEqual(report("not_re_evaluated").evaluation, envelopes.NotReEvaluated(2, 1))
        mismatched = report("mismatched")
        self.assertEqual(mismatched.checkpoint.pack.tree_size, 3)
        self.assertIsInstance(mismatched.program, envelopes.ProgramDiffers)
        malformed = report("malformed")
        self.assertIsInstance(malformed.receipt, envelopes.ReceiptMalformed)
        self.assertIsInstance(malformed.evidence.verdict, envelopes.TreeMalformedPack)
        not_complete = report("not_complete")
        self.assertEqual((not_complete.verdict_kind, not_complete.completeness),
                         ("window", "not_complete"))
        self.assertIsInstance(not_complete.evidence.verdict, envelopes.WindowIntact)

        drifted = golden("receipt_verification_report_reproduced.json")
        drifted["evaluation"] = {"status": "certified"}
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.ReceiptVerificationReport.from_json(drifted)

    def test_the_witness_axis_on_the_live_and_pack_reports(self):
        report = envelopes.VerifyReport.from_json(golden("verify_report_witnessed.json"))
        axis = report.witnesses
        self.assertIsInstance(axis, envelopes.WitnessesReport)
        [checkpoint] = axis.checkpoints
        self.assertEqual(checkpoint.tree_size, 2)
        verified, untrusted = checkpoint.witnesses
        self.assertEqual(verified.status, "verified")
        self.assertEqual(verified.attested_at, axis.earliest_attested_at)
        self.assertGreater(verified.no_later_than, verified.attested_at)
        self.assertIsNone(untrusted.no_later_than)
        self.assertIsNone(verified.detail)
        self.assertEqual(untrusted.status, "untrusted")
        self.assertIn("none of the supplied anchors", untrusted.detail)
        # Without any witness the field is simply absent.
        bare = envelopes.VerifyReport.from_json(golden("verify_report_consistent.json"))
        self.assertIsNone(bare.witnesses)

        pack = envelopes.PackVerificationReport.from_json(
            golden("pack_verification_report.json"), envelopes.parse_window_verification
        )
        self.assertIsInstance(pack.verdict, envelopes.WindowIntact)
        self.assertEqual(pack.witnesses, axis)

        for name, status in [
            ("witness_verdict_invalid.json", "invalid"),
            ("witness_verdict_unverified.json", "unverified"),
            ("witness_verdict_unsupported.json", "unsupported"),
        ]:
            verdict = envelopes.WitnessVerdict.from_json(golden(name))
            self.assertEqual(verdict.status, status)
            self.assertIsNotNone(verdict.detail)
        self.assertIsNone(
            envelopes.WitnessVerdict.from_json(golden("witness_verdict_invalid.json")).attested_at
        )

    def test_a_verdict_built_by_position_keeps_its_meaning(self):
        # Applications build these in their own tests.
        at = datetime(2026, 9, 16, 10, 20, 5, tzinfo=timezone.utc)
        verdict = envelopes.WitnessVerdict("rfc3161", "tsa", "untrusted", at, "no anchor")
        self.assertEqual(verdict.detail, "no anchor")
        self.assertIsNone(verdict.no_later_than)

    def test_an_audit_row_names_its_own_parameters(self):
        stamped = envelopes.AuditRow.from_json(golden("audit_row_self_describing.json"))
        self.assertEqual(stamped.parameters, ["account_id"])
        self.assertEqual(len(stamped.parameters), len(stamped.arguments))
        # Rows from before names were stamped carry none.
        older = envelopes.AuditRow.from_json(golden("audit_row_attested.json"))
        self.assertIsNone(older.parameters)
        # The named tail carries every rung the bare row does.
        named = envelopes.AuditRowNamed.from_json(golden("audit_row_named.json"))
        self.assertEqual(named.parameters, ["account_id"])
        self.assertEqual(named.semantics_version, 1)
        self.assertEqual(len(named.drawn_subjects), 2)
        # Evidence is never coerced, and the row's shapes hold: names
        # are strings, only an attested row carries them, one per
        # argument.
        for tamper in (
            lambda r: r.__setitem__("parameters", [1]),
            lambda r: r.pop("attestation"),
            lambda r: r.__setitem__("parameters", ["account_id", "extra"]),
        ):
            row = golden("audit_row_self_describing.json")
            tamper(row)
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.AuditRow.from_json(row)

    def test_an_audit_row_names_the_programme_that_admitted_it(self):
        row = envelopes.AuditRow.from_json(golden("audit_row_model_hash.json"))
        self.assertEqual(row.model_hash, "sha256:" + "c" * 64)
        self.assertIsNone(
            envelopes.AuditRow.from_json(golden("audit_row_self_describing.json")).model_hash
        )
        # One shape only, and only on the top rung: never null, never
        # another spelling, never without names and an attestation.
        for tamper in (
            lambda r: r.__setitem__("model_hash", None),
            lambda r: r.__setitem__("model_hash", "sha256:" + "C" * 64),
            lambda r: r.__setitem__("model_hash", "sha256:abc"),
            lambda r: r.pop("parameters"),
            lambda r: r.pop("attestation"),
        ):
            row = golden("audit_row_model_hash.json")
            tamper(row)
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.AuditRow.from_json(row)

    def test_an_audit_row_names_the_semantics_that_decided_it(self):
        row = envelopes.AuditRow.from_json(golden("audit_row_semantics_version.json"))
        self.assertEqual(row.semantics_version, 1)
        self.assertIsNone(
            envelopes.AuditRow.from_json(golden("audit_row_model_hash.json")).semantics_version
        )
        # A version from a later Morpholog reads too: integrity is about the
        # bytes, not the evaluator they name.
        later = golden("audit_row_semantics_version.json")
        later["semantics_version"] = 0xFFFFFFFF
        self.assertEqual(envelopes.AuditRow.from_json(later).semantics_version, 0xFFFFFFFF)
        for tamper in (
            lambda r: r.__setitem__("semantics_version", 0),
            lambda r: r.__setitem__("semantics_version", 0x100000000),
            lambda r: r.__setitem__("semantics_version", "1"),
            lambda r: r.__setitem__("semantics_version", True),
            lambda r: r.pop("model_hash"),
        ):
            row = golden("audit_row_semantics_version.json")
            tamper(row)
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.AuditRow.from_json(row)

    def test_an_audit_row_records_the_subjects_its_act_drew(self):
        row = envelopes.AuditRow.from_json(golden("audit_row_drawn_subjects.json"))
        self.assertEqual(
            row.drawn_subjects,
            ["01900000-0000-7000-8000-00000000000a", "01900000-0000-7000-8000-00000000000b"],
        )
        self.assertIsNone(
            envelopes.AuditRow.from_json(golden("audit_row_semantics_version.json")).drawn_subjects
        )
        # Drew nothing is an empty list, not an absent one.
        none_drawn = golden("audit_row_drawn_subjects.json")
        none_drawn["drawn_subjects"] = []
        self.assertEqual(envelopes.AuditRow.from_json(none_drawn).drawn_subjects, [])
        for tamper in (
            lambda r: r.__setitem__("drawn_subjects", [1]),
            lambda r: r.__setitem__("drawn_subjects", "01900000"),
            lambda r: r.pop("semantics_version"),
        ):
            row = golden("audit_row_drawn_subjects.json")
            tamper(row)
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.AuditRow.from_json(row)

    def test_an_audit_row_records_its_order_and_its_operations(self):
        row = envelopes.AuditRow.from_json(golden("audit_row_ordered.json"))
        assert row.ordering is not None
        self.assertEqual((row.ordering.audit_order, row.ordering.act_ordinal), (7, 1))
        self.assertEqual([op.op for op in row.ordering.operations], ["del", "noop"])
        self.assertIsNone(row.ordering.operations[0].asserted_in)
        self.assertIsNone(
            envelopes.AuditRow.from_json(golden("audit_row_drawn_subjects.json")).ordering
        )
        for tamper in (
            lambda r: r.pop("operations"),
            lambda r: r.pop("drawn_subjects"),
            lambda r: r.__setitem__("audit_order", 0),
            lambda r: r["operations"][0].__setitem__("op", "upsert"),
        ):
            row = golden("audit_row_ordered.json")
            tamper(row)
            with self.assertRaises(envelopes.EnvelopeError):
                envelopes.AuditRow.from_json(row)

    def test_the_activation_carries_its_migration_and_its_baseline(self):
        chunk = envelopes.AuditRow.from_json(golden("audit_row_baseline_chunk.json"))
        assert chunk.attestation is not None and chunk.ordering is not None
        self.assertEqual(chunk.transformation_name, "morpholog.baseline")
        self.assertEqual(chunk.attestation.mode, "migration")
        self.assertEqual((chunk.ordering.audit_order, chunk.ordering.act_ordinal), (1, 0))
        self.assertIsNotNone(chunk.ordering.operations[0].asserted_in)
        row = envelopes.AuditRow.from_json(golden("audit_row_activation.json"))
        assert row.attestation is not None and row.ordering is not None
        self.assertEqual(row.transformation_name, "morpholog.activate")
        self.assertEqual(row.attestation.mode, "migration")
        self.assertEqual(row.attestation.authenticated_by_oid, 10)
        self.assertEqual((row.ordering.audit_order, row.ordering.act_ordinal), (1, 1))
        self.assertEqual(row.ordering.operations, [])
        self.assertEqual(len(row.arguments), 4)
        unidentified = golden("audit_row_activation.json")
        unidentified["attestation"].pop("authenticated_by_oid")
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.AuditRow.from_json(unidentified)

    def test_a_present_null_is_malformed_on_its_own_rung(self):
        # Absent is the only spelling for "not on this rung". Each case is
        # a row whose other fields are lawful, so only the null is at stake.
        for golden_name, field in (
            ("audit_row_self_describing.json", "parameters"),
            ("audit_row_attested.json", "attestation"),
            ("audit_row_model_hash.json", "model_hash"),
            ("audit_row_semantics_version.json", "semantics_version"),
            ("audit_row_drawn_subjects.json", "drawn_subjects"),
            ("audit_row_ordered.json", "operations"),
        ):
            row = golden(golden_name)
            envelopes.AuditRow.from_json(row)
            row[field] = None
            with self.assertRaises(envelopes.EnvelopeError, msg=field):
                envelopes.AuditRow.from_json(row)

    def test_transact_outcomes(self):
        committed = envelopes.parse_atomic_outcome(golden("transact_committed.json"))
        self.assertIsInstance(committed, envelopes.AtomicCommitted)
        self.assertEqual([a.row for a in committed.acts], [1, 2])
        self.assertIsInstance(committed.acts[0].outcome, envelopes.Committed)
        self.assertEqual(committed.acts[1].outcome.emitted_intents[0].name, "AccountOpened")
        self.assertNotEqual(
            committed.acts[0].outcome.transition_id, committed.acts[1].outcome.transition_id
        )
        rejected = envelopes.parse_atomic_outcome(golden("transact_rejected.json"))
        self.assertIsInstance(rejected, envelopes.AtomicRejected)
        self.assertEqual(rejected.act, 2)
        self.assertEqual(rejected.rule, "balance_unique_by_account")
        self.assertTrue(rejected.witness)
        self.assertEqual(rejected.compared.op, "<=")
        in_session = envelopes.parse_atomic_outcome(golden("transact_rejected_session.json"))
        self.assertEqual((in_session.act, in_session.rule, in_session.witness), (1, None, []))
        self.assertIsNone(rejected.explanation)
        explained = envelopes.parse_atomic_outcome(
            golden("transact_rejected_with_explanation.json")
        )
        self.assertEqual(len(explained.explanation.rejection.also_refused), 1)
        # An act with a key the contract does not name is drift, even
        # one that would be overwritten.
        stray = golden("transact_committed.json")
        stray["acts"][0]["status"] = "committed"
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.parse_atomic_outcome(stray)
        # A coded error is not an outcome: the parser refuses it, the
        # adapter raises it.
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.parse_atomic_outcome(golden("transact_error.json"))

    def test_verify_report_divergent_and_tampered(self):
        report = envelopes.VerifyReport.from_json(golden("verify_report_divergent.json"))
        self.assertIsInstance(report.replay, envelopes.ReplayDivergent)
        self.assertEqual(report.replay.only_in_claims_table[0].predicate, "EveryKind")
        self.assertEqual(report.replay.only_in_replay, [])
        self.assertIn("finds no such claim", report.replay.conflicts[0].detail)
        self.assertIsInstance(report.tree, envelopes.TreeTampered)
        self.assertNotEqual(report.tree.recorded_root, report.tree.recomputed_root)

    def test_verify_report_respelt(self):
        report = envelopes.VerifyReport.from_json(golden("verify_report_respelt.json"))
        self.assertIsInstance(report.replay, envelopes.ReplayRespelt)
        self.assertFalse(report.passes)
        claim = report.replay.respelt[0]
        self.assertEqual(claim.first.args, claim.again.args)
        self.assertNotEqual(claim.first.asserted_in, claim.again.asserted_in)

    def test_verify_report_indeterminate(self):
        report = envelopes.VerifyReport.from_json(golden("verify_report_indeterminate.json"))
        self.assertIsInstance(report.replay, envelopes.ReplayIndeterminate)
        self.assertFalse(report.passes)
        baseline = report.replay.legacy_only_in_baseline[0]
        replay = report.replay.legacy_only_in_replay[0]
        self.assertEqual((baseline.predicate, baseline.args), (replay.predicate, replay.args))
        self.assertNotEqual(baseline.asserted_in, replay.asserted_in)

    def test_checkpoint_outcomes(self):
        created = envelopes.parse_checkpoint_outcome(golden("checkpoint_created.json"))
        self.assertIsInstance(created, envelopes.CheckpointCreated)
        self.assertEqual(created.checkpoint.tree_size, 2)
        self.assertIsNone(created.checkpoint.prev_checkpoint_hash)
        no_new = envelopes.parse_checkpoint_outcome(golden("checkpoint_no_new_rows.json"))
        self.assertIsInstance(no_new, envelopes.CheckpointNoNewRows)
        self.assertEqual(created.checkpoint.signatures, [])

    def test_a_covering_refusal_names_the_transition_and_the_prefix(self):
        refusal = envelopes.CheckpointRefusal.from_json(
            golden("checkpoint_refusal_not_covered.json")
        )
        self.assertEqual(refusal.code, "transition_not_covered")
        self.assertEqual(refusal.transition_id, "01990000-0000-7000-8000-000000000001")
        self.assertEqual(refusal.tree_size, 2)
        self.assertIn("retry", refusal.error)

    def test_a_signed_checkpoint_carries_its_signature(self):
        signed = envelopes.parse_checkpoint_outcome(golden("checkpoint_created_signed.json"))
        self.assertIsInstance(signed, envelopes.CheckpointCreated)
        sig = signed.checkpoint.signatures[0]
        self.assertIsInstance(sig, envelopes.TreeHeadSignature)
        self.assertEqual(sig.key_id, "audit-2026-q3")
        self.assertEqual(sig.purpose, "audit_checkpoint_v1")
        self.assertTrue(sig.public_key.startswith("ed25519-pub:"))
        self.assertTrue(sig.signature.startswith("ed25519-sig:"))
        witnessed = envelopes.parse_checkpoint_outcome(golden("checkpoint_created_witnessed.json"))
        [witness] = witnessed.checkpoint.witnesses
        self.assertEqual(witness.scheme, "rfc3161")
        self.assertEqual(witness.submitted_to, "http://timestamp.example/tsr")
        self.assertTrue(witness.proof.startswith("MIIB"))
        self.assertEqual(signed.checkpoint.witnesses, [])
        bare = envelopes.Checkpoint.from_json(golden("checkpoint_witnessed.json"))
        self.assertEqual(bare.witnesses, witnessed.checkpoint.witnesses)

    def test_every_tree_verdict_parses(self):
        for name, cls in [
            ("tree_verification_chain_broken.json", envelopes.TreeChainBroken),
            ("tree_verification_anchor_mismatch.json", envelopes.TreeAnchorMismatch),
            ("tree_verification_malformed_pack.json", envelopes.TreeMalformedPack),
            ("tree_verification_activation_faulty.json", envelopes.TreeActivationFaulty),
            ("tree_verification_unsupported_pack.json", envelopes.TreeUnsupportedPack),
            ("tree_verification_signature_invalid.json", envelopes.TreeSignatureInvalid),
            ("tree_verification_unauthorized_key.json", envelopes.TreeUnauthorizedKey),
            ("tree_verification_signature_required.json", envelopes.TreeSignatureRequired),
            ("tree_verification_signing_key_required.json", envelopes.TreeSigningKeyRequired),
        ]:
            self.assertIsInstance(envelopes.parse_tree_verification(golden(name)), cls)

    def test_prefix_pack_manifest(self):
        manifest = envelopes.PrefixPackManifest.from_json(golden("prefix_pack_manifest.json"))
        self.assertEqual(manifest.pack_format_version, 19)
        self.assertEqual(manifest.pack_kind, "prefix")
        self.assertEqual(manifest.morpholog_version, "0.0.0")
        self.assertEqual(manifest.checkpoint_count, 1)

    def test_every_window_verdict_parses(self):
        for name, cls in [
            ("window_verification_intact.json", envelopes.WindowIntact),
            (
                "window_verification_inconsistent_extension.json",
                envelopes.WindowInconsistentExtension,
            ),
            ("window_verification_row_not_included.json", envelopes.WindowRowNotIncluded),
            ("window_verification_anchor_mismatch.json", envelopes.WindowAnchorMismatch),
            ("window_verification_signature_invalid.json", envelopes.WindowSignatureInvalid),
            ("window_verification_signature_required.json", envelopes.WindowSignatureRequired),
            ("window_verification_malformed.json", envelopes.WindowMalformed),
        ]:
            self.assertIsInstance(envelopes.parse_window_verification(golden(name)), cls)

    def test_window_evidence_pack_with_proofs(self):
        pack = envelopes.WindowEvidencePack.from_json(golden("window_evidence_pack.json"))
        self.assertEqual(pack.manifest.pack_format_version, 19)
        self.assertEqual(pack.manifest.pack_kind, "window")
        self.assertIsInstance(pack.from_checkpoint, envelopes.Checkpoint)
        self.assertIsInstance(pack.to_checkpoint, envelopes.Checkpoint)
        self.assertEqual(len(pack.rows), len(pack.inclusion_proofs))
        self.assertIsInstance(pack.inclusion_proofs[0], envelopes.RowInclusionProof)
        self.assertEqual(pack.inclusion_proofs[0].leaf_index, 2)

    def test_selective_evidence_pack_and_every_verdict(self):
        pack = envelopes.SelectiveEvidencePack.from_json(golden("selective_evidence_pack.json"))
        self.assertEqual(pack.manifest.pack_format_version, 19)
        self.assertEqual(pack.manifest.pack_kind, "selective")
        self.assertIsInstance(pack.checkpoint, envelopes.Checkpoint)
        self.assertEqual(len(pack.rows), len(pack.inclusion_proofs))
        self.assertEqual(pack.inclusion_proofs[0].leaf_index, 1)

        cases = [
            ("selective_verification_intact.json", envelopes.SelectiveIntact),
            ("selective_verification_row_not_included.json", envelopes.SelectiveRowNotIncluded),
            ("selective_verification_anchor_mismatch.json", envelopes.SelectiveAnchorMismatch),
            ("selective_verification_signature_invalid.json", envelopes.SelectiveSignatureInvalid),
            (
                "selective_verification_signature_required.json",
                envelopes.SelectiveSignatureRequired,
            ),
            ("selective_verification_malformed.json", envelopes.SelectiveMalformed),
        ]
        for name, expected in cases:
            verdict = envelopes.parse_selective_verification(golden(name))
            self.assertIsInstance(verdict, expected, name)
        intact = envelopes.parse_selective_verification(
            golden("selective_verification_intact.json")
        )
        self.assertEqual(intact.rows_disclosed, 1)


class SessionEnvelopes(unittest.TestCase):
    def test_the_ready_line_carries_the_staleness_token_and_protocol(self):
        ready = envelopes.SessionReady.from_json(golden("session_ready.json"))
        self.assertEqual(ready.model_hash, "sha256:" + "0" * 64)
        self.assertEqual(ready.program, "envelopes")
        self.assertEqual(ready.protocol, 1)

    def test_the_error_receipt_carries_the_stable_code(self):
        unknown = envelopes.SessionErrorReceipt.from_json(
            golden("session_error_receipt_commit_outcome_unknown.json")
        )
        self.assertEqual(unknown.code, "commit_outcome_unknown")
        self.assertEqual(unknown.row, 18)
        receipt = envelopes.SessionErrorReceipt.from_json(golden("session_error_receipt.json"))
        self.assertEqual(receipt.code, "serialization_failure")
        self.assertEqual(receipt.row, 17)
        self.assertIn("could not be decided", receipt.error)

    def test_an_uncoded_error_is_drift_not_a_receipt(self):
        with self.assertRaises(envelopes.EnvelopeError):
            envelopes.SessionErrorReceipt.from_json(
                {"error": "prose only", "row": 1, "status": "error"}
            )


if __name__ == "__main__":
    unittest.main()


class AnchorEvidence(unittest.TestCase):
    def test_a_passing_verdict_names_the_anchor_it_matched(self) -> None:
        for name, parse in [
            ("tree_verification_intact_anchored.json", envelopes.parse_tree_verification),
            ("window_verification_intact_anchored.json", envelopes.parse_window_verification),
            (
                "selective_verification_intact_anchored.json",
                envelopes.parse_selective_verification,
            ),
        ]:
            verdict = parse(golden(name))
            assert verdict.anchor is not None, name
            self.assertEqual(verdict.anchor.tree_size, 2, name)
            self.assertTrue(verdict.anchor.checkpoint_hash.startswith("sha256:"), name)

    def test_a_report_without_the_field_still_reads(self) -> None:
        for name, parse in [
            ("window_verification_intact.json", envelopes.parse_window_verification),
            ("selective_verification_intact.json", envelopes.parse_selective_verification),
        ]:
            self.assertIsNone(parse(golden(name)).anchor, name)
