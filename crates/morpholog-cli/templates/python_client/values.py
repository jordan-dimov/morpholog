"""Value codecs for the Morpholog CLI contract, both directions.

Decode: tagged wire values (``{"type": ..., "value": ...}``) into bare
Python values, a quantity keeping its unit. Encode: bare Python values into the ``--args-named``
codec's JSON shapes. Exactness is the contract: decimals travel as
strings end to end and become ``decimal.Decimal``, never a float;
timestamps are aware ``datetime`` objects, and a naive datetime is
refused on write because an instant must name an instant. A duration
is a ``Duration``: an exact count of nanoseconds, which ``timedelta``
cannot hold.

A collection argument needs no encoder of its own - the generated
request model encodes it element by element, each item passing through
``encode_named`` as the scalar it is.
"""

from __future__ import annotations

import hashlib
import json
import re
from dataclasses import dataclass
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal
from fractions import Fraction
from math import gcd
from typing import TypeVar

# The schema pattern for decimal text, mirrored from the binary's
# argument codec: optional sign, no leading zeros, optional fraction.
# ASCII digits only and the whole text, as the binary reads it.
_DECIMAL_PATTERN = re.compile(r"^-?(0|[1-9]\d*)(\.\d+)?$", re.ASCII)
# The schema's `date` and `date-time` formats (RFC 3339), and the
# schema's duration pattern, ASCII digits only, as the binary reads it.
_DATE_PATTERN = re.compile(r"^\d{4}-\d{2}-\d{2}$")
_TIMESTAMP_PATTERN = re.compile(
    r"^\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}:\d{2}(\.\d+)?([Zz]|[+-]\d{2}:\d{2})$"
)
_DURATION_PATTERN = re.compile(
    r"^-?PT(?=\d)(\d{1,19}H)?(\d{1,19}M)?(\d{1,19}(\.\d{1,9})?S)?$", re.ASCII
)


class CodecError(ValueError):
    """A value that cannot cross the wire contract in this direction."""


@dataclass(frozen=True)
class Quantity:
    """A tagged quantity: an exact amount and the unit it carried."""

    amount: Decimal
    unit: str


@dataclass(frozen=True)
class Exact:
    """A number no decimal holds, as a refusal or a trace reports it: the
    exact ratio, and the unit when it is a quantity. A rule can compute
    and compare one; no claim, intent or argument carries one."""

    value: Fraction
    unit: str | None = None


_NANOS_PER_SECOND = 1_000_000_000
# The binary's range: a signed 64-bit count of seconds plus nanoseconds,
# so the negative end reaches one second further than the positive one.
_DURATION_MIN = -(2**63) * _NANOS_PER_SECOND - (_NANOS_PER_SECOND - 1)
_DURATION_MAX = (2**63 - 1) * _NANOS_PER_SECOND + (_NANOS_PER_SECOND - 1)


@dataclass(frozen=True, order=True)
class Duration:
    """An exact span of time, in nanoseconds, as the binary holds it.

    ``Duration.from_iso("PT90M") == Duration.from_iso("PT1H30M")``, and
    ``to_iso()`` writes the one spelling the binary writes, so a digest
    over a duration commits as the kernel's does. No arithmetic: the
    client carries the value, the programme computes with it.
    """

    nanoseconds: int

    def __post_init__(self) -> None:
        # bool is an int to Python, never a duration.
        if type(self.nanoseconds) is not int:
            raise CodecError(f"a Duration counts whole nanoseconds, not {self.nanoseconds!r}")
        if not _DURATION_MIN <= self.nanoseconds <= _DURATION_MAX:
            raise CodecError(f"{self.nanoseconds} nanoseconds is outside the binary's range")

    @classmethod
    def from_iso(cls, text: str) -> Duration:
        """Read the wire's spelling: ISO 8601 exact time units, as the
        schema's pattern states, and refuse every other."""
        # The whole text: `$` alone would also match before a final newline.
        # The pattern bounds every number, so int() below reads at most 19
        # digits.
        if not isinstance(text, str):
            raise CodecError(f"duration {text!r} is not an exact span like PT6H")
        match = _DURATION_PATTERN.fullmatch(text)
        if match is None:
            raise CodecError(f"duration {text!r} is not an exact span like PT6H")
        hours, minutes, seconds, fraction = match.groups()
        whole = int(hours[:-1]) * 3600 if hours else 0
        whole += int(minutes[:-1]) * 60 if minutes else 0
        whole += int(seconds.split(".")[0].rstrip("S")) if seconds else 0
        nanos = whole * _NANOS_PER_SECOND
        if fraction:
            nanos += int(fraction[1:].ljust(9, "0"))
        return cls(-nanos if text.startswith("-") else nanos)

    def to_iso(self) -> str:
        """The binary's own spelling: the largest units first, none that
        is zero, and ``PT0S`` for nothing at all."""
        size = abs(self.nanoseconds)
        whole, fraction = divmod(size, _NANOS_PER_SECOND)
        hours, rest = divmod(whole, 3600)
        minutes, seconds = divmod(rest, 60)
        text = "PT"
        if hours:
            text += f"{hours}H"
        if minutes:
            text += f"{minutes}M"
        if seconds or fraction or not (hours or minutes):
            text += str(seconds)
            if fraction:
                text += "." + f"{fraction:09d}".rstrip("0")
            text += "S"
        return "-" + text if self.nanoseconds < 0 else text

    @classmethod
    def from_timedelta(cls, value: timedelta) -> Duration:
        """A ``timedelta``, exactly: it holds microseconds."""
        if not isinstance(value, timedelta):
            raise CodecError(f"expected a timedelta, got {value!r}")
        micros = (value.days * 86_400 + value.seconds) * 1_000_000 + value.microseconds
        return cls(micros * 1_000)

    def to_timedelta(self) -> timedelta:
        """The same span as a ``timedelta``, or a refusal: never rounded."""
        micros, rest = divmod(self.nanoseconds, 1_000)
        if rest:
            raise CodecError(f"{self.to_iso()} is finer than a microsecond; timedelta would round it")
        try:
            return timedelta(microseconds=micros)
        except OverflowError as exc:
            raise CodecError(f"{self.to_iso()} is outside timedelta's range") from exc


def _expect_str(what: str, value: object) -> str:
    """The wire carries these kinds as JSON strings, always. Accepting
    a number here would be coercion, not decoding - ``Decimal(1.1)``
    smuggles a float in inexactly, and that path must not exist."""
    if not isinstance(value, str):
        raise CodecError(f"{what} must arrive as a string: {value!r}")
    return value


def parse_decimal(text: object) -> Decimal:
    """Wire decimal text -> exact ``Decimal``. Only the wire pattern is
    read: ``NaN``, exponents and leading zeros are refused, not parsed."""
    return Decimal(_wire_decimal(_expect_str("a decimal", text)))


def _wire_decimal(text: str) -> str:
    """The text, if it is a decimal the kernel holds as written: the wire
    pattern, at most 28 fractional digits, and its digits as one integer
    below 2^96, trailing zeros counted. Past that the kernel refuses
    rather than rounds, and so does this client on both directions."""
    if not _DECIMAL_PATTERN.fullmatch(text):
        raise CodecError(f"decimal {text!r} is outside the wire pattern")
    whole, _, fraction = text.lstrip("-").partition(".")
    digits = whole + fraction
    # Thirty written digits cannot fit, and `int` refuses thousands with
    # its own error; the count keeps the refusal this codec's.
    if len(fraction) > 28 or len(digits) > 29 or int(digits) >= 1 << 96:
        raise CodecError(
            f"decimal {text!r} is not one the kernel holds as written: at most 28 "
            f"fractional digits, with an unsigned, unscaled coefficient smaller than 2^96"
        )
    return text


def parse_date(text: object) -> date:
    """Wire civil date (ISO 8601 ``YYYY-MM-DD``) -> ``date``. A year
    outside 1-9999, which the binary can write, has no ``date``."""
    text = _expect_str("a date", text)
    if not _DATE_PATTERN.match(text):
        raise CodecError(f"date {text!r} is not YYYY-MM-DD")
    try:
        return date.fromisoformat(text)
    except ValueError as exc:
        raise CodecError(f"date {text!r}: {exc}") from exc


def parse_timestamp(text: object) -> datetime:
    """Wire instant (RFC 3339) -> aware ``datetime``.

    Sub-microsecond fractions are refused by name rather than silently
    truncated: ``datetime`` carries microseconds, and an exact instant
    that cannot be represented exactly should fail loudly.
    """
    text = _expect_str("a timestamp", text)
    if not _TIMESTAMP_PATTERN.match(text):
        raise CodecError(f"timestamp {text!r} is not an RFC 3339 instant with an offset")
    fraction = re.search(r"\.(\d+)", text)
    if fraction and len(fraction.group(1)) > 6:
        raise CodecError(
            f"timestamp {text!r} carries sub-microsecond precision, which "
            f"Python's datetime cannot represent exactly"
        )
    try:
        return datetime.fromisoformat(text.upper())
    except ValueError as exc:
        raise CodecError(f"timestamp {text!r}: {exc}") from exc


def encode_decimal(value: Decimal) -> str:
    """``Decimal`` -> wire decimal text. Plain form always -
    ``Decimal.__str__`` goes scientific for some values, which the
    schema pattern (rightly) refuses - and NaN/Inf are not numbers the
    contract knows. A value crosses as written or not at all. The limit
    is read off the digits and exponent before any text is written,
    since ``format`` writes about as many characters as the exponent."""
    exponent = value.as_tuple().exponent
    if not isinstance(exponent, int):
        raise CodecError(f"{value} is not a decimal the kernel holds")
    if exponent < -28 or len(value.as_tuple().digits) + max(exponent, 0) > 29:
        raise CodecError(f"{value} is beyond the decimal the kernel holds as written")
    return _wire_decimal(format(value, "f"))


def encode_timestamp(value: datetime) -> str:
    """Aware ``datetime`` -> RFC 3339 text. Naive datetimes are refused:
    an instant must name an instant, and a naive datetime names one only
    relative to an unstated zone."""
    if value.tzinfo is None:
        raise CodecError(f"naive datetime {value!r}; an instant must carry its offset")
    return value.astimezone(timezone.utc).isoformat().replace("+00:00", "Z")


def encode_named(value: object) -> object:
    """A bare Python value -> its ``--args-named`` JSON shape.

    Strings pass through (subjects are opaque; quantity amounts arrive
    as ``Decimal``); the declaration supplies units and kinds, so the
    named codec never tags.
    """
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        return value
    if isinstance(value, Decimal):
        return encode_decimal(value)
    if isinstance(value, datetime):
        # Checked before date: datetime is a date subclass.
        return encode_timestamp(value)
    if isinstance(value, date):
        return value.isoformat()
    if isinstance(value, Duration):
        return value.to_iso()
    raise CodecError(f"no named-codec encoding for {type(value).__name__}: {value!r}")


def digest(*values: object) -> str:
    """``sha256:<hex>`` over these values in order, the bytes the
    programme's ``digest(...)`` hashes, so a commitment computed here is
    the one the record later holds a reveal to.

    Each value is encoded as the record stores it: a ``str`` is a
    subject, a ``Decimal`` a decimal with its scale trimmed (so
    ``Decimal("100.00")`` and ``Decimal("100")`` commit alike), a ``bool``
    a bool, a ``date`` a date, an aware ``datetime`` an instant, a
    ``Duration`` a duration in the binary's one spelling, a ``Quantity``
    its unit and its trimmed amount, and a ``list``
    or ``tuple`` a list in its order, so a row is a tuple of its fields
    in declared order. A ``dict`` is refused: it has no declared order.
    An ``int`` or a ``float`` is refused rather than read as a decimal, and
    so is a naive datetime: a commitment the kernel could not reproduce
    is worse than none. No database, subprocess or network.
    """
    if not values:
        raise CodecError("digest takes at least one value")
    preimage = _digest_preimage(values)
    return "sha256:" + hashlib.sha256(preimage.encode("utf-8")).hexdigest()


def digest_set(members: list[object] | tuple[object, ...]) -> str:
    """``sha256:<hex>`` over the distinct members of one list, whatever
    their order: the bytes the programme's ``digest_set(...)`` hashes.
    Members are encoded as ``digest`` encodes a value, so a row is a
    tuple of its fields in declared order and keeps that order."""
    if not isinstance(members, (list, tuple)):
        raise CodecError(f"digest_set takes a list, not {type(members).__name__}")
    preimage = _set_preimage(members)
    return "sha256:" + hashlib.sha256(preimage.encode("utf-8")).hexdigest()


def _set_preimage(members: list[object] | tuple[object, ...]) -> str:
    # Each member's key text once, ordered by its UTF-8 bytes.
    texts = {_jsonb_text(_value_key(member)) for member in members}
    ordered = sorted(texts, key=lambda text: text.encode("utf-8"))
    return '["set", [' + ", ".join(ordered) + "]]"


def _jsonb_text(value: object) -> str:
    # PostgreSQL's jsonb text: ", " between items, non-ASCII as it is,
    # the short escapes and \u00xx for the other control characters,
    # which is what json.dumps writes with these settings.
    return json.dumps(value, separators=(", ", ": "), ensure_ascii=False)


def _digest_preimage(values: tuple[object, ...]) -> str:
    return _jsonb_text([_value_key(value) for value in values])


def _value_key(value: object) -> list[object]:
    # bool before the rest: it is an int subclass.
    if isinstance(value, bool):
        return ["bool", value]
    if isinstance(value, str):
        return ["subject", value]
    if isinstance(value, Decimal):
        return ["decimal", _trimmed_decimal(value)]
    if isinstance(value, datetime):
        # datetime before date: it is a date subclass.
        return ["timestamp", _trimmed_timestamp(encode_timestamp(value))]
    if isinstance(value, date):
        return ["date", value.isoformat()]
    if isinstance(value, Duration):
        return ["duration", value.to_iso()]
    if isinstance(value, Quantity):
        return ["quantity", value.unit, _trimmed_decimal(value.amount)]
    if isinstance(value, (list, tuple)):
        return ["collection", [_value_key(item) for item in value]]
    raise CodecError(
        "digest takes a str, a Decimal, a bool, a date, an aware datetime, a Duration, "
        "a Quantity, or a list or tuple of them, "
        f"not {type(value).__name__}: {value!r}"
    )


def _trimmed_decimal(value: Decimal) -> str:
    """``trim_scale(numeric)::text``: no trailing zeros, no exponent, and
    a zero is ``0`` whatever its sign or scale. Trimmed on the digits
    before any text is written, so a long scale costs nothing and no
    non-zero digit is ever dropped; ``Decimal.normalize`` would round to
    the context's precision instead."""
    sign, digits, exponent = value.as_tuple()
    if not isinstance(exponent, int):
        raise CodecError(f"{value} is not a decimal the kernel holds")
    if value == 0:
        return "0"
    cut = len(digits)
    while digits[cut - 1] == 0:
        cut -= 1
    return encode_decimal(Decimal((sign, digits[:cut], exponent + len(digits) - cut)))


def _trimmed_timestamp(text: str) -> str:
    """The stored instant's text: a fraction only when non-zero, with
    its trailing zeros trimmed."""
    if "." not in text:
        return text
    whole, fraction = text[:-1].split(".")
    fraction = fraction.rstrip("0")
    return f"{whole}.{fraction}Z" if fraction else f"{whole}Z"


def decode_tagged(tagged: object) -> object:
    """A tagged wire value -> a bare Python value. Strict on shape: an
    unknown tag or a malformed payload raises rather than passing
    through, because a silently skipped value is contract drift."""
    if not isinstance(tagged, dict) or set(tagged) != {"type", "value"}:
        raise CodecError(f"not a tagged value: {tagged!r}")
    tag, value = tagged["type"], tagged["value"]
    match tag:
        case "subject":
            return _expect_str("a subject", value)
        case "decimal":
            return parse_decimal(value)
        case "bool":
            if not isinstance(value, bool):
                raise CodecError(f"a bool must arrive as a boolean: {value!r}")
            return value
        case "date":
            return parse_date(value)
        case "timestamp":
            return parse_timestamp(value)
        case "duration":
            return Duration.from_iso(_expect_str("a duration", value))
        case "quantity":
            if (
                not isinstance(value, dict)
                or set(value) != {"amount", "unit"}
                or not isinstance(value["unit"], str)
            ):
                raise CodecError(f"malformed quantity payload: {value!r}")
            return Quantity(parse_decimal(value["amount"]), value["unit"])
        case "collection":
            if not isinstance(value, list):
                raise CodecError(f"a collection must arrive as an array: {value!r}")
            return [decode_tagged(item) for item in value]
        case _:
            raise CodecError(f"unknown value tag {tag!r}")


_NUMERATOR_PATTERN = re.compile(r"^-?[1-9]\d*$", re.ASCII)
_DENOMINATOR_PATTERN = re.compile(r"^[1-9]\d*$", re.ASCII)
_BUDGET = 2**4096


def _a_decimal_holds(numerator: int, denominator: int) -> bool:
    """As the kernel decides: a denominator of twos and fives, at most 28
    places, a coefficient under 2^96."""
    rest, twos, fives = denominator, 0, 0
    while rest % 2 == 0:
        rest //= 2
        twos += 1
    while rest % 5 == 0:
        rest //= 5
        fives += 1
    places = max(twos, fives)
    if rest != 1 or places > 28:
        return False
    return abs(numerator * 10**places // denominator) < 2**96


def decode_reported(tagged: object) -> object:
    """A value a refusal or a trace reports: a tagged value, or an exact
    fraction as the kernel writes one: reduced, its denominator positive,
    within 4096 bits, and no decimal."""
    if not isinstance(tagged, dict) or tagged.get("type") != "fraction":
        return decode_tagged(tagged)
    if set(tagged) != {"type", "value"}:
        raise CodecError(f"not a tagged value: {tagged!r}")
    value = tagged["value"]
    if (
        not isinstance(value, dict)
        or not {"numerator", "denominator"} <= set(value) <= {"numerator", "denominator", "unit"}
        or not isinstance(value.get("unit", ""), str)
    ):
        raise CodecError(f"malformed fraction payload: {value!r}")
    num, den = value["numerator"], value["denominator"]
    if not (
        isinstance(num, str)
        and isinstance(den, str)
        and _NUMERATOR_PATTERN.fullmatch(num)
        and _DENOMINATOR_PATTERN.fullmatch(den)
        and gcd(int(num), int(den)) == 1
    ):
        raise CodecError(f"not a reduced fraction: {value!r}")
    n, d = int(num), int(den)
    if abs(n) >= _BUDGET or d >= _BUDGET:
        raise CodecError(f"a fraction past 4096 bits: {value!r}")
    if _a_decimal_holds(n, d):
        raise CodecError(f"a decimal holds this fraction, so it arrives as one: {value!r}")
    return Exact(Fraction(n, d), value.get("unit"))


# The generated read and payload models read their fields through these,
# so a wrong kind names the field it arrived in.


def named_fields(owner: str, args: dict[str, object], fields: tuple[str, ...]) -> None:
    """A named claim carries exactly its declared fields."""
    if set(args) != set(fields):
        raise CodecError(
            f"{owner}: fields {sorted(args)} are not the declared {sorted(fields)}; "
            f"the programme has changed since this client was generated"
        )


def named_text(where: str, value: object) -> str:
    if not isinstance(value, str):
        raise CodecError(f"{where}: expected a string, got {value!r}")
    return value


def named_bool(where: str, value: object) -> bool:
    if not isinstance(value, bool):
        raise CodecError(f"{where}: expected a boolean, got {value!r}")
    return value


def named_decimal(where: str, value: object) -> Decimal:
    try:
        return parse_decimal(value)
    except CodecError as exc:
        raise CodecError(f"{where}: {exc}") from exc


def named_date(where: str, value: object) -> date:
    try:
        return parse_date(value)
    except CodecError as exc:
        raise CodecError(f"{where}: {exc}") from exc


def named_timestamp(where: str, value: object) -> datetime:
    try:
        return parse_timestamp(value)
    except CodecError as exc:
        raise CodecError(f"{where}: {exc}") from exc


def named_duration(where: str, value: object) -> Duration:
    try:
        return Duration.from_iso(_expect_str("a duration", value))
    except CodecError as exc:
        raise CodecError(f"{where}: {exc}") from exc


def quantity_amount(where: str, value: object, unit: str) -> Decimal:
    """A decoded quantity's amount, held to the unit its declaration names."""
    if not isinstance(value, Quantity) or value.unit != unit:
        raise CodecError(f"{where}: expected a quantity in {unit}, got {value!r}")
    return value.amount


_K = TypeVar("_K")


def decoded(where: str, value: object, kind: type[_K]) -> _K:
    """A value ``decode_tagged`` produced, held to its declared kind. A
    ``datetime`` is a ``date`` to Python, but not to the contract."""
    if not isinstance(value, kind) or (kind is date and isinstance(value, datetime)):
        raise CodecError(f"{where}: expected {kind.__name__}, got {value!r}")
    return value
