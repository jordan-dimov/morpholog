"""The client's digest against the kernel's golden: one file holds both
encoders to the same bytes, so a commitment computed before the close is
the one the record holds a reveal to."""

import json
import unittest
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal

from _support import TEMPLATES_DIR
from python_client import values
from python_client.values import CodecError, digest, digest_set

GOLDEN = TEMPLATES_DIR.parents[1] / "morpholog-core" / "tests" / "golden" / "digest_v1.json"
# The tags the helper takes bare values for; the rest have no bare form
# in this client and are refused.
BARE = {"subject", "decimal", "bool", "date", "timestamp", "duration", "quantity", "collection"}


def _bare(arg: dict) -> bool:
    if arg["type"] == "collection":
        return all(_bare(item) for item in arg["value"])
    return arg["type"] in BARE


class AgainstTheKernelsGolden(unittest.TestCase):
    def test_the_golden_is_the_kernels(self):
        self.assertTrue(GOLDEN.is_file(), GOLDEN)

    def test_every_bare_case_digests_to_the_kernels_bytes(self):
        cases = json.loads(GOLDEN.read_text())
        covered = set()
        for case in cases:
            if case.get("builtin") == "digest_set" or not all(map(_bare, case["args"])):
                continue
            try:
                bare = [values.decode_tagged(arg) for arg in case["args"]]
            except CodecError:
                # An instant finer than a microsecond: the client refuses
                # it on decode, so it can never commit to one either.
                continue
            with self.subTest(case["name"]):
                self.assertEqual(values._digest_preimage(tuple(bare)), case["preimage"])
                self.assertEqual(digest(*bare), case["digest"])
            covered.add(case["name"])
        self.assertGreaterEqual(len(covered), 20)
        quantities = {"quantity", "quantity_trimmed", "quantity_other_unit", "quantity_in_a_row"}
        self.assertLessEqual(quantities, covered)

    def test_every_set_case_digests_to_the_kernels_bytes(self):
        cases = [c for c in json.loads(GOLDEN.read_text()) if c.get("builtin") == "digest_set"]
        for case in cases:
            members = values.decode_tagged(case["args"][0])
            for given in (members, tuple(members), list(reversed(members))):
                with self.subTest(case["name"]):
                    self.assertEqual(values._set_preimage(given), case["preimage"])
                    self.assertEqual(digest_set(given), case["digest"])
        self.assertGreaterEqual(len(cases), 14)


class WhatTheHelperRefuses(unittest.TestCase):
    def test_an_int_or_a_float_is_not_a_decimal(self):
        for value in (1, 1.0, 100):
            with self.subTest(repr(value)), self.assertRaises(CodecError):
                digest(value)

    def test_a_naive_datetime_and_a_non_finite_decimal_are_refused(self):
        with self.assertRaises(CodecError):
            digest(datetime(2026, 6, 1, 12))
        with self.assertRaises(CodecError):
            digest(Decimal("NaN"))
        with self.assertRaises(CodecError):
            digest()


class WhatTheKernelCanHold(unittest.TestCase):
    """A commitment over a decimal the kernel would round could never be
    revealed, so the codec refuses it at the kernel's own limits: a
    96-bit coefficient and 28 decimal places."""

    def test_the_largest_and_smallest_decimals_are_the_kernels(self):
        digest(Decimal("79228162514264337593543950335"))
        digest(Decimal("-79228162514264337593543950335"))
        digest(Decimal("0.0000000000000000000000000001"))
        for too_far in ("79228162514264337593543950336", "1E+29", "1E-29", "1E+1000000"):
            with self.subTest(too_far), self.assertRaises(CodecError):
                digest(Decimal(too_far))

    def test_trailing_zeros_past_the_limit_are_not_precision(self):
        """The digest hashes the stored key with its scale trimmed, so a
        value the encoder refuses for its written scale still commits as
        its trimmed twin; a non-zero digit past the limit is refused by
        both, and a zero of any scale is the key ``0`` at no cost."""
        long_one = Decimal("1." + "0" * 29)
        self.assertEqual(digest(long_one), digest(Decimal("1")))
        with self.assertRaises(CodecError):
            values.encode_decimal(long_one)
        self.assertEqual(digest(Decimal("0E-40")), digest(Decimal("0")))
        self.assertEqual(digest(Decimal("100." + "0" * 30000)), digest(Decimal("100")))
        self.assertEqual(digest(Decimal("0E-1000000000")), digest(Decimal("0")))
        for too_far in ("1E-29", "1.00000000000000000000000000001"):
            with self.subTest(too_far), self.assertRaises(CodecError):
                digest(Decimal(too_far))
            with self.subTest(too_far), self.assertRaises(CodecError):
                values.encode_decimal(Decimal(too_far))


class WhatTheHelperEquates(unittest.TestCase):
    def test_scale_is_not_part_of_a_decimal(self):
        self.assertEqual(digest(Decimal("100.00")), digest(Decimal("100")))
        self.assertEqual(digest(Decimal("-0.0")), digest(Decimal("0")))

    def test_an_instant_at_another_offset_is_the_same_instant(self):
        utc = datetime(2026, 6, 1, 12, tzinfo=timezone.utc)
        plus_one = datetime(2026, 6, 1, 13, tzinfo=timezone(timedelta(hours=1)))
        self.assertEqual(digest(utc), digest(plus_one))

    def test_a_set_is_its_distinct_members_and_a_row_keeps_its_order(self):
        a, b = ("w1", Decimal("1")), ("w2", Decimal("2"))
        self.assertEqual(digest_set([a, b]), digest_set([b, a, b]))
        self.assertNotEqual(digest_set([("w1", Decimal("1"))]), digest_set([(Decimal("1"), "w1")]))
        self.assertNotEqual(digest([a, b]), digest([b, a]))
        self.assertNotEqual(digest_set([a, b]), digest([a, b]))
        with self.assertRaises(CodecError):
            digest_set([{"starts": "x"}])
        with self.assertRaises(CodecError):
            digest_set("ab")

    def test_kinds_and_order_tell_values_apart(self):
        self.assertNotEqual(digest(True), digest("true"))
        self.assertNotEqual(digest(Decimal("1")), digest("1"))
        self.assertNotEqual(digest("a", "b"), digest("b", "a"))
        self.assertNotEqual(digest(date(2026, 6, 1)), digest("2026-06-01"))


if __name__ == "__main__":
    unittest.main()
