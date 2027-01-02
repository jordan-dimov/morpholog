"""Typed models for every machine-readable envelope the CLI prints.

One frozen dataclass per `$defs` entry of `morpholog schema --result`,
each with a strict ``from_json``: unknown keys raise, missing required
keys raise. That strictness is the drift tripwire - if a future binary
grows an envelope field this client does not know, the parse fails
loudly instead of silently dropping data.

Tagged values inside envelopes are decoded to bare Python values
(``decimal.Decimal``, ``datetime.date``, aware ``datetime``,
``values.Quantity``); ``to_json`` prints any of them back. Named
claims keep their wire-true bare values, and the generated read models
in ``models.py`` parse those by declared kind.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass, field, fields, is_dataclass
from datetime import date, datetime
from decimal import Decimal
from fractions import Fraction
from collections.abc import Set as AbstractSet
from typing import Callable, Generic, TypeVar

from . import values


class EnvelopeError(ValueError):
    """An envelope that does not match the pinned contract."""


_T = TypeVar("_T")


class _Fields:
    """An envelope object whose key set ``_strict`` has checked, read one
    field at a time. Each reader holds the value to the type the schema
    publishes and raises ``EnvelopeError`` otherwise: nothing is coerced,
    a boolean is not an integer, and an absent optional key reads as its
    default only where the schema lets it be absent."""

    def __init__(self, name: str, data: dict[str, object]) -> None:
        self.name = name
        self.data = data

    def __contains__(self, key: str) -> bool:
        return key in self.data

    def fail(self, key: str, expected: str) -> EnvelopeError:
        return EnvelopeError(
            f"{self.name}: `{key}` must be {expected}, got {self.data.get(key)!r}"
        )

    def raw(self, key: str) -> object:
        return self.data.get(key)

    def text(self, key: str) -> str:
        value = self.data.get(key)
        if not isinstance(value, str):
            raise self.fail(key, "a string")
        return value

    def optional_text(self, key: str) -> str | None:
        """A key the envelope may leave out; null is not a spelling of absent."""
        if key not in self.data:
            return None
        return self.text(key)

    def nullable_text(self, key: str) -> str | None:
        if self.data.get(key) is None:
            return None
        return self.text(key)

    def integer(self, key: str, minimum: int | None = None) -> int:
        value = self.data.get(key)
        if isinstance(value, bool) or not isinstance(value, int):
            raise self.fail(key, "an integer")
        if minimum is not None and value < minimum:
            raise self.fail(key, f"at least {minimum}")
        return value

    def optional_integer(self, key: str, minimum: int | None = None) -> int | None:
        if key not in self.data:
            return None
        return self.integer(key, minimum)

    def flag(self, key: str) -> bool:
        value = self.data.get(key)
        if not isinstance(value, bool):
            raise self.fail(key, "a boolean")
        return value

    def constant(self, key: str, expected: str) -> None:
        if self.data.get(key) != expected:
            raise self.fail(key, repr(expected))

    def member(self, key: str, known: AbstractSet[str]) -> str:
        value = self.data.get(key)
        if not isinstance(value, str) or value not in known:
            raise self.fail(key, f"one of {sorted(known)}")
        return value

    def array(
        self, key: str, parse: Callable[[object], _T], *, non_empty: bool = False
    ) -> list[_T]:
        """A required array, each item read by ``parse``."""
        value = self.data.get(key)
        if not isinstance(value, list) or (non_empty and not value):
            raise self.fail(key, "a non-empty array" if non_empty else "an array")
        return [parse(item) for item in value]

    def optional_array(
        self, key: str, parse: Callable[[object], _T], *, non_empty: bool = False
    ) -> list[_T]:
        """An array the envelope may leave out, read as empty when it does."""
        if key not in self.data:
            return []
        return self.array(key, parse, non_empty=non_empty)

    def texts(self, key: str) -> list[str]:
        return self.array(key, lambda item: _text(f"{self.name}.{key}", item))

    def tagged(self, key: str) -> object:
        return _tagged(f"{self.name}.{key}", self.data.get(key))

    def reported(self, key: str) -> object:
        """A value a refusal or a trace reports, an exact fraction too."""
        try:
            return values.decode_reported(self.data.get(key))
        except values.CodecError as exc:
            raise EnvelopeError(f"{self.name}.{key}: {exc}") from exc

    def timestamp(self, key: str) -> datetime:
        return _timestamp(f"{self.name}.{key}", self.data.get(key))

    def optional_timestamp(self, key: str) -> datetime | None:
        if key not in self.data:
            return None
        return self.timestamp(key)

    def nullable_timestamp(self, key: str) -> datetime | None:
        if self.data.get(key) is None:
            return None
        return self.timestamp(key)

    def actor(self, key: str) -> str:
        """A tagged subject: the only kind an actor is."""
        value = self.data.get(key)
        if not isinstance(value, dict) or value.get("type") != "subject":
            raise self.fail(key, "a tagged subject")
        return _text(f"{self.name}.{key}", self.tagged(key))

    def nested(self, key: str, parse: Callable[[object], _T]) -> _T:
        return parse(self.data.get(key))

    def optional_nested(self, key: str, parse: Callable[[object], _T]) -> _T | None:
        """An object the envelope may leave out."""
        if key not in self.data:
            return None
        return parse(self.data[key])


def _one_blame(data: _Fields) -> None:
    """A refusal blames one comparison or reports every branch of an ``or``, never both."""
    if "compared" in data and "compared_branches" in data:
        raise EnvelopeError(f"{data.name}: carries both compared and compared_branches")


def _strict(
    name: str,
    payload: object,
    required: AbstractSet[str],
    optional: AbstractSet[str] = frozenset(),
) -> _Fields:
    if not isinstance(payload, dict):
        raise EnvelopeError(f"{name}: expected an object, got {payload!r}")
    keys = set(payload)
    missing = required - keys
    unknown = keys - required - optional
    if missing:
        raise EnvelopeError(f"{name}: missing key(s) {sorted(missing)} in {payload!r}")
    if unknown:
        raise EnvelopeError(
            f"{name}: unknown key(s) {sorted(unknown)} - the binary's contract "
            f"has drifted past this generated client; regenerate it"
        )
    return _Fields(name, payload)


def _text(where: str, value: object) -> str:
    if not isinstance(value, str):
        raise EnvelopeError(f"{where}: expected a string, got {value!r}")
    return value


def _tagged(where: str, value: object) -> object:
    """A tagged value, decoded; a malformed one is an envelope error."""
    try:
        return values.decode_tagged(value)
    except values.CodecError as exc:
        raise EnvelopeError(f"{where}: {exc}") from exc


def _timestamp(where: str, value: object) -> datetime:
    try:
        return values.parse_timestamp(value)
    except values.CodecError as exc:
        raise EnvelopeError(f"{where}: {exc}") from exc


def _bare(where: str, value: object) -> object:
    """A named-codec value: a string, a boolean, or an array of them."""
    if isinstance(value, str | bool):
        return value
    if isinstance(value, list):
        return [_bare(where, item) for item in value]
    raise EnvelopeError(f"{where}: {value!r} is not a named value")


def _bare_args(where: str, value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise EnvelopeError(f"{where}: expected an object, got {value!r}")
    return {_text(where, k): _bare(f"{where}.{k}", v) for k, v in value.items()}


def _tagged_item(value: object) -> object:
    return _tagged("a tagged value", value)


_HASH = re.compile(r"^sha256:[0-9a-f]{64}$")


def _hash(data: _Fields, key: str) -> str:
    """A programme or model hash: `sha256:` and 64 lowercase hex digits."""
    value = data.text(key)
    if not _HASH.match(value):
        raise data.fail(key, "sha256: and 64 lowercase hex digits")
    return value


def parse_list(payload: object, parse: Callable[[object], _T]) -> list[_T]:
    """A JSON array the binary printed, each item read by ``parse``."""
    if not isinstance(payload, list):
        raise EnvelopeError(f"expected an array, got {payload!r}")
    return [parse(item) for item in payload]


def _by_status(payload: object, label: str, mapping: dict[str, Callable[[object], _T]]) -> _T:
    """Dispatch a status-discriminated union to its model. An unknown
    or missing discriminator is drift, refused with the union named.
    Generic so each parser keeps its advertised return type under a
    static checker."""
    status = payload.get("status") if isinstance(payload, dict) else None
    parse = mapping.get(status) if isinstance(status, str) else None
    if parse is None:
        raise EnvelopeError(f"not {label}: {payload!r}")
    return parse(payload)


@dataclass(frozen=True)
class ClaimInstance:
    predicate: str
    args: list[object] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> ClaimInstance:
        data = _strict("claim", payload, {"predicate", "args"})
        return cls(predicate=data.text("predicate"), args=data.array("args", _tagged_item))


@dataclass(frozen=True)
class IntentInstance:
    name: str
    args: list[object] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> IntentInstance:
        data = _strict("intent", payload, {"name", "args"})
        return cls(name=data.text("name"), args=data.array("args", _tagged_item))


@dataclass(frozen=True)
class NamedClaim:
    """One row of the named read: bare values keyed by declared field."""

    predicate: str
    args: dict[str, object]

    @classmethod
    def from_json(cls, payload: object) -> NamedClaim:
        data = _strict("named claim", payload, {"predicate", "args"})
        return cls(predicate=data.text("predicate"), args=_bare_args("named claim", data.raw("args")))


@dataclass(frozen=True)
class ClaimRead(ClaimInstance):
    """One claim of the claims read, with `asserted_in`: the transition
    whose commit made it present. Read now, that is the database's own
    record, which no audit leaf covers; read `as_of` a transition, it is
    taken from replaying the audit history.

    A ``ClaimInstance``, so a seam typed on the plain row takes it. A
    ``list`` is invariant: a Protocol returning ``list[ClaimInstance]``
    still refuses ``list[ClaimRead]``, where ``Sequence[ClaimInstance]``
    takes it. Equality stays per class."""

    # Redeclared without the base's default, so `asserted_in` can follow.
    args: list[object]
    asserted_in: str

    @classmethod
    def from_json(cls, payload: object) -> ClaimRead:
        data = _strict("claim read", payload, {"predicate", "args", "asserted_in"})
        return cls(
            predicate=data.text("predicate"),
            args=data.array("args", _tagged_item),
            asserted_in=data.text("asserted_in"),
        )


@dataclass(frozen=True)
class RespeltClaim:
    """One claim the table kept twice, because a figure in it was written
    two ways, as ``1`` and as ``1.0``: the spelling held first, and the one
    kept beside it. Rows decided before semantics version 11 could do this.
    Each names the transition that admitted it."""

    first: ClaimRead
    again: ClaimRead

    @classmethod
    def from_json(cls, payload: object) -> RespeltClaim:
        data = _strict("respelt claim", payload, {"first", "again"})
        return cls(
            first=data.nested("first", ClaimRead.from_json),
            again=data.nested("again", ClaimRead.from_json),
        )


@dataclass(frozen=True)
class NamedClaimRead(NamedClaim):
    """One row of the named claims read, with `asserted_in` as on
    ``ClaimRead``, and a ``NamedClaim`` as ``ClaimRead`` is a
    ``ClaimInstance``."""

    asserted_in: str

    @classmethod
    def from_json(cls, payload: object) -> NamedClaimRead:
        data = _strict("named claim read", payload, {"predicate", "args", "asserted_in"})
        return cls(
            predicate=data.text("predicate"),
            args=_bare_args("named claim read", data.raw("args")),
            asserted_in=data.text("asserted_in"),
        )


@dataclass(frozen=True)
class Committed:
    transition_id: str
    actor: str
    asserted_claims: list[ClaimInstance]
    # How many claims the record did not hold before the act. A claim already
    # held is in `asserted_claims` and not counted here.
    new_claims: int
    retracted_claims: list[ClaimInstance]
    emitted_intents: list[IntentInstance]
    # What the act drew from `new Subject()`, in draw order. A draw that
    # reached no admitted claim is still listed.
    drawn_subjects: list[str]

    @classmethod
    def from_json(cls, payload: object) -> Committed:
        data = _strict(
            "committed outcome",
            payload,
            {
                "status",
                "transition_id",
                "actor",
                "asserted_claims",
                "new_claims",
                "retracted_claims",
                "emitted_intents",
                "drawn_subjects",
            },
        )
        data.constant("status", "committed")
        return cls(
            transition_id=data.text("transition_id"),
            actor=data.actor("actor"),
            asserted_claims=data.array("asserted_claims", ClaimInstance.from_json),
            new_claims=data.integer("new_claims", minimum=0),
            retracted_claims=data.array("retracted_claims", ClaimInstance.from_json),
            emitted_intents=data.array("emitted_intents", IntentInstance.from_json),
            drawn_subjects=data.texts("drawn_subjects"),
        )


@dataclass(frozen=True)
class WitnessBinding:
    """A variable and the value it held where the refused rule failed. A
    variable a loop over a list bound has the item's index, from 0."""

    var: str
    value: object
    index: int | None = None

    @classmethod
    def from_json(cls, payload: object) -> WitnessBinding:
        data = _strict("witness binding", payload, {"var", "value"}, {"index"})
        return cls(
            var=data.text("var"),
            value=data.reported("value"),
            index=data.optional_integer("index", minimum=0),
        )


@dataclass(frozen=True)
class Compared:
    """The two values a refused rule compared, and the operator as the source spells it."""

    op: str
    left: object
    right: object

    @classmethod
    def from_json(cls, payload: object) -> Compared:
        data = _strict("compared", payload, {"op", "left", "right"})
        return cls(
            op=data.text("op"), left=data.reported("left"), right=data.reported("right")
        )


@dataclass(frozen=True)
class Rejected:
    reason: str
    # The refused rule's stable identifier: an invariant's name, or a named
    # gate's. None when the gate has no name - never the rendered
    # expression, so this is safe to assert on where `reason` is not.
    rule: str | None = None
    explanation: Explanation | None = None
    # Empty when the runtime could not attribute the refusal to one
    # iteration; the key is then absent from the envelope entirely.
    witness: list[WitnessBinding] = field(default_factory=list)
    # The comparison the refusal blamed, with its two evaluated values.
    # None when it blamed none, or could not evaluate it.
    compared: Compared | None = None
    # For a refused `or` of comparisons, each branch's two values in
    # branch order; `compared` is then None.
    compared_branches: list[Compared] = field(default_factory=list)
    # On a refusal by a named gate: the act's parameters the gate reads,
    # in parameter order, possibly none. A static dependency, not a
    # judgement of which input is wrong. None for an invariant or an
    # unnamed gate.
    related_parameters: list[str] | None = None

    @classmethod
    def from_json(cls, payload: object) -> Rejected:
        data = _strict(
            "rejected outcome",
            payload,
            {"status", "reason"},
            {
                "explanation",
                "rule",
                "witness",
                "compared",
                "compared_branches",
                "related_parameters",
            },
        )
        data.constant("status", "rejected")
        _one_blame(data)
        return cls(
            reason=data.text("reason"),
            rule=data.optional_text("rule"),
            explanation=data.optional_nested("explanation", Explanation.from_json),
            witness=data.optional_array("witness", WitnessBinding.from_json, non_empty=True),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
            related_parameters=(
                data.texts("related_parameters")
                if "related_parameters" in data
                else None
            ),
        )


@dataclass(frozen=True)
class Errored:
    """A traced proposal whose transformation raised a kernel error:
    nothing was committed, ``code`` is always ``kernel_error``, and
    ``kind`` says which kernel error it was."""

    code: str
    error: str
    kind: str

    @classmethod
    def from_json(cls, payload: object) -> Errored:
        data = _strict("errored result", payload, {"status", "code", "error", "kind"})
        data.constant("status", "errored")
        data.constant("code", "kernel_error")
        return cls(
            code="kernel_error",
            error=data.text("error"),
            kind=data.member("kind", KERNEL_ERROR_KINDS),
        )


def parse_run_outcome(payload: object) -> Committed | Rejected:
    """The ``propose`` outcome envelope: a lawful business outcome
    either way. (The wire keeps the historical ``run_outcome`` name in
    the pinned schema; only the command verb changed.)"""
    parsers: dict[str, Callable[[object], Committed | Rejected]] = {
        "committed": Committed.from_json,
        "rejected": Rejected.from_json,
    }
    return _by_status(payload, "a propose outcome", parsers)


@dataclass(frozen=True)
class AtomicAct:
    """One act's receipt inside a committed ``transact``: its 1-based
    ``row`` and the committed outcome, with its own transition id."""

    row: int
    outcome: Committed

    @classmethod
    def from_json(cls, payload: object) -> AtomicAct:
        # Strict on the wire shape first, so a stray key - `status`
        # included - is drift, never silently rewritten.
        data = _strict(
            "atomic act",
            payload,
            {
                "row",
                "transition_id",
                "actor",
                "asserted_claims",
                "new_claims",
                "retracted_claims",
                "emitted_intents",
                "drawn_subjects",
            },
        )
        body = {k: v for k, v in data.data.items() if k != "row"}
        body["status"] = "committed"
        return cls(row=data.integer("row", minimum=1), outcome=Committed.from_json(body))


@dataclass(frozen=True)
class AtomicCommitted:
    """Every act committed, in order, as one decision."""

    acts: list[AtomicAct]

    @classmethod
    def from_json(cls, payload: object) -> AtomicCommitted:
        data = _strict("atomic committed", payload, {"status", "acts"}, optional={"row"})
        data.constant("status", "committed")
        data.optional_integer("row", minimum=1)
        return cls(acts=data.array("acts", AtomicAct.from_json, non_empty=True))


@dataclass(frozen=True)
class AtomicRejected:
    """The first refused act, by 1-based position, and nothing written:
    the acts before it were staged and rolled back, and get no receipt.
    ``rule``, ``witness``, ``compared`` and ``related_parameters`` are as
    on ``Rejected``, for the act that refused; the values may be ones the
    rolled-back prefix staged. ``explanation``, when asked for, is that
    act's too: the acts after it were never judged."""

    act: int
    reason: str
    rule: str | None = None
    witness: list[WitnessBinding] = field(default_factory=list)
    compared: Compared | None = None
    compared_branches: list[Compared] = field(default_factory=list)
    related_parameters: list[str] | None = None
    explanation: Explanation | None = None

    @classmethod
    def from_json(cls, payload: object) -> AtomicRejected:
        data = _strict(
            "atomic rejected",
            payload,
            {"status", "act", "reason"},
            optional={
                "rule",
                "witness",
                "compared",
                "compared_branches",
                "related_parameters",
                "explanation",
                "row",
            },
        )
        data.constant("status", "rejected")
        data.optional_integer("row", minimum=1)
        _one_blame(data)
        return cls(
            act=data.integer("act", minimum=1),
            reason=data.text("reason"),
            rule=data.optional_text("rule"),
            witness=data.optional_array("witness", WitnessBinding.from_json, non_empty=True),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
            related_parameters=(
                data.texts("related_parameters")
                if "related_parameters" in data
                else None
            ),
            explanation=data.optional_nested("explanation", Explanation.from_json),
        )


def parse_atomic_outcome(payload: object) -> AtomicCommitted | AtomicRejected:
    """A ``transact`` outcome: committed or rejected. A coded error is
    not an outcome and is raised by the adapter."""
    parsers: dict[str, Callable[[object], AtomicCommitted | AtomicRejected]] = {
        "committed": AtomicCommitted.from_json,
        "rejected": AtomicRejected.from_json,
    }
    return _by_status(payload, "a transact outcome", parsers)


@dataclass(frozen=True)
class RenderedClaim:
    predicate: str
    rendered: str

    @classmethod
    def from_json(cls, payload: object) -> RenderedClaim:
        data = _strict("rendered claim", payload, {"predicate", "rendered"})
        return cls(predicate=data.text("predicate"), rendered=data.text("rendered"))


@dataclass(frozen=True)
class RequireHeld:
    match_count: int

    @classmethod
    def from_json(cls, payload: object) -> RequireHeld:
        data = _strict("require held", payload, {"status", "match_count"})
        data.constant("status", "held")
        return cls(match_count=data.integer("match_count", minimum=0))


@dataclass(frozen=True)
class RequireRejected:
    reason: str
    failing_sub_expression: str | None = None
    directly_missing_claims: list[RenderedClaim] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> RequireRejected:
        data = _strict(
            "require rejected",
            payload,
            {"status", "reason"},
            {"failing_sub_expression", "directly_missing_claims"},
        )
        data.constant("status", "rejected")
        return cls(
            reason=data.text("reason"),
            failing_sub_expression=data.optional_text("failing_sub_expression"),
            directly_missing_claims=data.optional_array(
                "directly_missing_claims", RenderedClaim.from_json
            ),
        )


@dataclass(frozen=True)
class BindBound:
    bindings: list[WitnessBinding]

    @classmethod
    def from_json(cls, payload: object) -> BindBound:
        data = _strict("bind bound", payload, {"status", "bindings"})
        data.constant("status", "bound")
        return cls(bindings=data.array("bindings", WitnessBinding.from_json))


@dataclass(frozen=True)
class BindNoMatch:
    failing_sub_expression: str | None = None
    directly_missing_claims: list[RenderedClaim] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> BindNoMatch:
        data = _strict(
            "bind no match",
            payload,
            {"status"},
            {"failing_sub_expression", "directly_missing_claims"},
        )
        data.constant("status", "no_match")
        return cls(
            failing_sub_expression=data.optional_text("failing_sub_expression"),
            directly_missing_claims=data.optional_array(
                "directly_missing_claims", RenderedClaim.from_json
            ),
        )


@dataclass(frozen=True)
class BindMultipleMatches:
    count: int

    @classmethod
    def from_json(cls, payload: object) -> BindMultipleMatches:
        data = _strict("bind multiple matches", payload, {"status", "count"})
        data.constant("status", "multiple_matches")
        return cls(count=data.integer("count", minimum=0))


def _parse_require_outcome(payload: object) -> RequireHeld | RequireRejected:
    parsers: dict[str, Callable[[object], RequireHeld | RequireRejected]] = {
        "held": RequireHeld.from_json,
        "rejected": RequireRejected.from_json,
    }
    return _by_status(payload, "a require outcome", parsers)


def _parse_bind_outcome(payload: object) -> BindBound | BindNoMatch | BindMultipleMatches:
    parsers: dict[str, Callable[[object], BindBound | BindNoMatch | BindMultipleMatches]] = {
        "bound": BindBound.from_json,
        "no_match": BindNoMatch.from_json,
        "multiple_matches": BindMultipleMatches.from_json,
    }
    return _by_status(payload, "a bind outcome", parsers)


@dataclass(frozen=True)
class RequireStep:
    expression: str
    outcome: RequireHeld | RequireRejected
    # The gate's stable identifier, when its author gave it one. Hold this
    # rather than `expression`, which any rewording changes.
    name: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> RequireStep:
        data = _strict("require step", payload, {"kind", "expression", "outcome"}, {"name"})
        data.constant("kind", "require")
        return cls(
            expression=data.text("expression"),
            outcome=data.nested("outcome", _parse_require_outcome),
            name=data.optional_text("name"),
        )


@dataclass(frozen=True)
class BindStep:
    expression: str
    outcome: BindBound | BindNoMatch | BindMultipleMatches
    name: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> BindStep:
        data = _strict("bind step", payload, {"kind", "expression", "outcome"}, {"name"})
        data.constant("kind", "bind_one")
        return cls(
            expression=data.text("expression"),
            outcome=data.nested("outcome", _parse_bind_outcome),
            name=data.optional_text("name"),
        )


@dataclass(frozen=True)
class LetStep:
    name: str
    value: object

    @classmethod
    def from_json(cls, payload: object) -> LetStep:
        data = _strict("let step", payload, {"kind", "name", "value"})
        data.constant("kind", "let")
        return cls(name=data.text("name"), value=data.tagged("value"))


@dataclass(frozen=True)
class LetNewSubjectStep:
    name: str
    subject: object

    @classmethod
    def from_json(cls, payload: object) -> LetNewSubjectStep:
        data = _strict("let new subject step", payload, {"kind", "name", "subject"})
        data.constant("kind", "let_new_subject")
        return cls(name=data.text("name"), subject=data.tagged("subject"))


@dataclass(frozen=True)
class AssertStep:
    """A claim admitted. The wire kind is `assert`, which is what the
    surface language spells `admit`."""

    claim: ClaimInstance

    @classmethod
    def from_json(cls, payload: object) -> AssertStep:
        data = _strict("assert step", payload, {"kind", "claim"})
        data.constant("kind", "assert")
        return cls(claim=data.nested("claim", ClaimInstance.from_json))


@dataclass(frozen=True)
class RetractStep:
    predicate: str
    retracted: list[ClaimInstance]

    @classmethod
    def from_json(cls, payload: object) -> RetractStep:
        data = _strict("retract step", payload, {"kind", "predicate", "retracted"})
        data.constant("kind", "retract")
        return cls(
            predicate=data.text("predicate"),
            retracted=data.array("retracted", ClaimInstance.from_json),
        )


@dataclass(frozen=True)
class EmitStep:
    intent: IntentInstance

    @classmethod
    def from_json(cls, payload: object) -> EmitStep:
        data = _strict("emit step", payload, {"kind", "intent"})
        data.constant("kind", "emit")
        return cls(intent=data.nested("intent", IntentInstance.from_json))


@dataclass(frozen=True)
class ForIteration:
    item: object
    trace: list[TraceStep]

    @classmethod
    def from_json(cls, payload: object) -> ForIteration:
        data = _strict("for iteration", payload, {"item", "trace"})
        return cls(item=data.tagged("item"), trace=data.array("trace", parse_trace_step))


@dataclass(frozen=True)
class ForStep:
    binding: str
    iterations: list[ForIteration]

    @classmethod
    def from_json(cls, payload: object) -> ForStep:
        data = _strict("for step", payload, {"kind", "binding", "iterations"})
        data.constant("kind", "for")
        return cls(
            binding=data.text("binding"),
            iterations=data.array("iterations", ForIteration.from_json),
        )


@dataclass(frozen=True)
class ForEachIteration:
    claim: ClaimInstance
    trace: list[TraceStep]

    @classmethod
    def from_json(cls, payload: object) -> ForEachIteration:
        data = _strict("for each iteration", payload, {"claim", "trace"})
        return cls(
            claim=data.nested("claim", ClaimInstance.from_json),
            trace=data.array("trace", parse_trace_step),
        )


@dataclass(frozen=True)
class ForEachStep:
    """A `for` over the claims a pattern matches: one iteration per claim."""

    predicate: str
    iterations: list[ForEachIteration]

    @classmethod
    def from_json(cls, payload: object) -> ForEachStep:
        data = _strict("for each step", payload, {"kind", "predicate", "iterations"})
        data.constant("kind", "for_each")
        return cls(
            predicate=data.text("predicate"),
            iterations=data.array("iterations", ForEachIteration.from_json),
        )


@dataclass(frozen=True)
class IfStep:
    expression: str
    taken: bool
    trace: list[TraceStep]

    @classmethod
    def from_json(cls, payload: object) -> IfStep:
        data = _strict("if step", payload, {"kind", "expression", "taken", "trace"})
        data.constant("kind", "if")
        return cls(
            expression=data.text("expression"),
            taken=data.flag("taken"),
            trace=data.array("trace", parse_trace_step),
        )


@dataclass(frozen=True)
class InvariantCheckStep:
    name: str
    expression: str
    held: bool

    @classmethod
    def from_json(cls, payload: object) -> InvariantCheckStep:
        data = _strict("invariant check step", payload, {"kind", "name", "expression", "held"})
        data.constant("kind", "invariant_check")
        return cls(
            name=data.text("name"), expression=data.text("expression"), held=data.flag("held")
        )


TraceStep = (
    RequireStep
    | BindStep
    | LetStep
    | LetNewSubjectStep
    | AssertStep
    | RetractStep
    | EmitStep
    | ForStep
    | ForEachStep
    | IfStep
    | InvariantCheckStep
)


def parse_trace_step(payload: object) -> TraceStep:
    """One `--trace` step, by declared kind."""
    kind = payload.get("kind") if isinstance(payload, dict) else None
    by_kind: dict[str, Callable[[object], TraceStep]] = {
        "require": RequireStep.from_json,
        "bind_one": BindStep.from_json,
        "let": LetStep.from_json,
        "let_new_subject": LetNewSubjectStep.from_json,
        "assert": AssertStep.from_json,
        "retract": RetractStep.from_json,
        "emit": EmitStep.from_json,
        "for": ForStep.from_json,
        "for_each": ForEachStep.from_json,
        "if": IfStep.from_json,
        "invariant_check": InvariantCheckStep.from_json,
    }
    parse = by_kind.get(kind) if isinstance(kind, str) else None
    if parse is None:
        raise EnvelopeError(f"unknown trace step kind in {payload!r}")
    return parse(payload)


@dataclass(frozen=True)
class TracedEnvelope:
    result: Committed | Rejected | Errored
    trace: list[TraceStep]

    @classmethod
    def from_json(cls, payload: object) -> TracedEnvelope:
        data = _strict("traced envelope", payload, {"result", "trace"})
        result = data.raw("result")
        status = result.get("status") if isinstance(result, dict) else None
        parsed: Committed | Rejected | Errored
        if status == "errored":
            parsed = Errored.from_json(result)
        else:
            parsed = parse_run_outcome(result)
        return cls(result=parsed, trace=data.array("trace", parse_trace_step))


@dataclass(frozen=True)
class TransitionRef:
    transformation: str
    args: list[object]
    actor: str
    # The decision time the explanation used: the start of the read
    # transaction its state came from. None where there was none.
    decided_at: datetime | None = None

    @classmethod
    def from_json(cls, payload: object) -> TransitionRef:
        data = _strict(
            "transition ref",
            payload,
            {"transformation", "args", "actor"},
            {"decided_at"},
        )
        return cls(
            transformation=data.text("transformation"),
            args=list(data.texts("args")),
            actor=data.text("actor"),
            decided_at=data.optional_timestamp("decided_at"),
        )


@dataclass(frozen=True)
class MissingClaim:
    predicate: str
    rendered: str
    candidate_supplier_transformations: list[str]

    @classmethod
    def from_json(cls, payload: object) -> MissingClaim:
        data = _strict(
            "missing claim",
            payload,
            {"predicate", "rendered", "candidate_supplier_transformations"},
        )
        return cls(
            predicate=data.text("predicate"),
            rendered=data.text("rendered"),
            candidate_supplier_transformations=data.texts("candidate_supplier_transformations"),
        )


@dataclass(frozen=True)
class FailedGate:
    """A gate of the act that did not hold."""

    gate: str
    statement_kind: str
    directly_missing_claims: list[MissingClaim]
    # The gate's stable identifier, when its author gave it one. `gate` is
    # prose that any rewording changes; this does not move.
    rule: str | None = None
    # The bindings the failing part was judged under, as a refusal of the
    # same proposal would carry them. Empty when nothing was in scope.
    witness: list[WitnessBinding] = field(default_factory=list)
    compared: Compared | None = None
    compared_branches: list[Compared] = field(default_factory=list)
    # The act's parameters a named gate reads: possibly empty, None for an
    # unnamed gate. Read by the gate, not judged wrong.
    related_parameters: list[str] | None = None

    @classmethod
    def from_json(cls, payload: object) -> FailedGate:
        data = _strict(
            "failed gate",
            payload,
            {"gate", "statement_kind", "directly_missing_claims"},
            {"rule", "witness", "compared", "compared_branches", "related_parameters"},
        )
        _one_blame(data)
        return cls(
            gate=data.text("gate"),
            statement_kind=data.member("statement_kind", {"require", "bind_one"}),
            directly_missing_claims=data.array("directly_missing_claims", MissingClaim.from_json),
            rule=data.optional_text("rule"),
            witness=data.optional_array("witness", WitnessBinding.from_json, non_empty=True),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
            related_parameters=(
                data.texts("related_parameters")
                if "related_parameters" in data
                else None
            ),
        )


@dataclass(frozen=True)
class GateRejection(FailedGate):
    """The gate that refused the act."""

    # The act's other gates that fail on the same state and arguments, in
    # the order the body meets them: one entry for each failure, so a gate
    # that fails for two rows is here twice. At most 100. Two may fail for
    # one reason, and to mend them all may not be enough.
    also_refused: list[FailedGate] = field(default_factory=list)
    # Some of the act was not looked at for those: past the hundredth, past
    # an error, or past a time window longer than its gate allows. It does
    # not say that more would be found.
    also_refused_cut: bool = False

    @classmethod
    def from_json(cls, payload: object) -> GateRejection:
        data = _strict(
            "gate rejection",
            payload,
            {"kind", "gate", "statement_kind", "directly_missing_claims"},
            {
                "rule",
                "witness",
                "compared",
                "compared_branches",
                "related_parameters",
                "also_refused",
                "also_refused_cut",
            },
        )
        data.constant("kind", "gate")
        _one_blame(data)
        also_refused = data.optional_array("also_refused", FailedGate.from_json, non_empty=True)
        if len(also_refused) > 100:
            raise data.fail("also_refused", "at most 100 gates")
        cut = "also_refused_cut" in data
        if cut and not data.flag("also_refused_cut"):
            raise data.fail("also_refused_cut", "true, or no key at all")
        return cls(
            gate=data.text("gate"),
            statement_kind=data.member("statement_kind", {"require", "bind_one", "emit"}),
            directly_missing_claims=data.array("directly_missing_claims", MissingClaim.from_json),
            rule=data.optional_text("rule"),
            witness=data.optional_array("witness", WitnessBinding.from_json, non_empty=True),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
            related_parameters=(
                data.texts("related_parameters")
                if "related_parameters" in data
                else None
            ),
            also_refused=also_refused,
            also_refused_cut=cut,
        )


@dataclass(frozen=True)
class BrokenCase:
    """One case a rule on the record fails for."""

    # Which case: every name the left side of the rule binds.
    case: list[WitnessBinding]
    # What failed in it. Two cases can have one witness, never one `case`.
    witness: list[WitnessBinding] = field(default_factory=list)
    compared: Compared | None = None
    compared_branches: list[Compared] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> BrokenCase:
        data = _strict(
            "broken case", payload, {"case"}, {"witness", "compared", "compared_branches"}
        )
        _one_blame(data)
        return cls(
            case=data.array("case", WitnessBinding.from_json),
            witness=data.optional_array("witness", WitnessBinding.from_json, non_empty=True),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
        )


@dataclass(frozen=True)
class InvariantRejection:
    name: str
    rule: str
    # The bindings at the violation, as a refusal of the same proposal
    # would carry them. Empty when the failing part binds nothing.
    witness: list[WitnessBinding] = field(default_factory=list)
    compared: Compared | None = None
    compared_branches: list[Compared] = field(default_factory=list)
    # The cases the rule fails for, of those admission checked, the one
    # above first. At most 100. Empty for a rule that has no cases to tell
    # apart, which is any but an `implies` or a `forall`.
    broken_cases: list[BrokenCase] = field(default_factory=list)
    # How many cases failed, listed or not. None with no list.
    broken_in_all: int | None = None

    @classmethod
    def from_json(cls, payload: object) -> InvariantRejection:
        data = _strict(
            "invariant rejection",
            payload,
            {"kind", "name", "rule"},
            {"witness", "compared", "compared_branches", "broken_cases", "broken_in_all"},
        )
        data.constant("kind", "invariant")
        _one_blame(data)
        if ("broken_cases" in data) != ("broken_in_all" in data):
            raise data.fail("broken_in_all", "present exactly when broken_cases is")
        broken_cases = data.optional_array("broken_cases", BrokenCase.from_json, non_empty=True)
        if len(broken_cases) > 100:
            raise data.fail("broken_cases", "at most 100 cases")
        return cls(
            name=data.text("name"),
            rule=data.text("rule"),
            witness=data.optional_array("witness", WitnessBinding.from_json, non_empty=True),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
            broken_cases=broken_cases,
            broken_in_all=data.optional_integer("broken_in_all", 1),
        )


@dataclass(frozen=True)
class ErrorRejection:
    message: str

    @classmethod
    def from_json(cls, payload: object) -> ErrorRejection:
        data = _strict("error rejection", payload, {"kind", "message"})
        data.constant("kind", "error")
        return cls(message=data.text("message"))


def _parse_rejection(payload: object) -> GateRejection | InvariantRejection | ErrorRejection:
    kind = payload.get("kind") if isinstance(payload, dict) else None
    match kind:
        case "gate":
            return GateRejection.from_json(payload)
        case "invariant":
            return InvariantRejection.from_json(payload)
        case "error":
            return ErrorRejection.from_json(payload)
        case _:
            raise EnvelopeError(f"unknown rejection kind in {payload!r}")


@dataclass(frozen=True)
class Explanation:
    transition: TransitionRef
    rejection: GateRejection | InvariantRejection | ErrorRejection | None

    @property
    def admissible(self) -> bool:
        return self.rejection is None

    @classmethod
    def from_json(cls, payload: object) -> Explanation:
        data = _strict("explanation", payload, {"transition", "verdict"}, optional={"row"})
        # Through the session, the request row rides beside the verdict.
        data.optional_integer("row", minimum=1)
        verdict = data.raw("verdict")
        rejection: GateRejection | InvariantRejection | ErrorRejection | None
        if verdict == "admissible":
            rejection = None
        else:
            rejection = _strict("verdict", verdict, {"rejected"}).nested(
                "rejected", _parse_rejection
            )
        return cls(transition=data.nested("transition", TransitionRef.from_json), rejection=rejection)


@dataclass(frozen=True)
class ExplainedActs:
    """Several acts explained as one decision: one explanation per act,
    in order, ending at the first that is not admissible."""

    acts: list[Explanation]

    @property
    def admissible(self) -> bool:
        return all(act.admissible for act in self.acts)

    @classmethod
    def from_json(cls, payload: object) -> ExplainedActs:
        data = _strict("explained_acts", payload, {"acts"}, optional={"row"})
        # Through the session, the request row rides beside the acts.
        data.optional_integer("row", minimum=1)
        return cls(acts=data.array("acts", Explanation.from_json, non_empty=True))

    @classmethod
    def answering(cls, payload: object, requested: int) -> ExplainedActs:
        """The explanations of ``requested`` acts: one per act up to the
        first that is not admissible, and none after it. An answer that
        stops early on an admissible act, or runs past the acts sent, is a
        broken contract, never a verdict: read as one, a lost act would
        look admitted."""
        explained = cls.from_json(payload)
        *before, last = explained.acts
        if not all(act.admissible for act in before):
            raise EnvelopeError("explained_acts: an explanation follows an act that is not admissible")
        count = len(explained.acts)
        if count > requested or (count < requested and last.admissible):
            raise EnvelopeError(f"explained_acts: {count} explanations for {requested} acts")
        return explained


@dataclass(frozen=True)
class SessionReady:
    """The first and only unprompted line a ``morpholog session``
    emits. ``model_hash`` is the canonical rules-identity hash the
    programme was pinned at; ``protocol`` is the wire's own version,
    distinct from the binary's. ``identity`` is ``closed`` when every
    actor needs a grant and ``open`` when an actor nobody restricted may
    be asserted by any login: a host that promises enforced identity
    refuses to start on ``open``."""

    identity: str
    model_hash: str
    morpholog_version: str
    program: str
    protocol: int

    @classmethod
    def from_json(cls, payload: object) -> SessionReady:
        data = _strict(
            "session ready",
            payload,
            {"identity", "model_hash", "morpholog_version", "program", "protocol", "status"},
        )
        data.constant("status", "ready")
        return cls(
            identity=data.member("identity", IDENTITIES),
            model_hash=_hash(data, "model_hash"),
            morpholog_version=data.text("morpholog_version"),
            program=data.text("program"),
            protocol=data.integer("protocol", minimum=1),
        )


#: Whether a deployment needs a grant for every actor.
IDENTITIES = frozenset({"open", "closed"})


#: The codes a proposal can fail with - the schema's
#: ``propose_error_code``, which a test holds this set to. Only one of
#: these, other than ``commit_outcome_unknown``, lets a caller treat a
#: proposal as not committed; any other code is read as unknown.
PROPOSE_ERROR_CODES = frozenset(
    {
        "actor_assertion_unauthorised",
        "commit_outcome_unknown",
        "deadlock_detected",
        "duplicate_intent",
        "invalid_arguments",
        "invalid_request",
        "kernel_error",
        "not_committed",
        "serialization_failure",
        "unknown_transformation",
    }
)


#: The codes whose request is safe to submit again as it is: the
#: transaction was aborted by the database, for a serialization conflict
#: or a deadlock, before anything was recorded.
RETRIABLE_CODES = frozenset({"serialization_failure", "deadlock_detected"})

#: The codes that say nothing was recorded: every published code but
#: ``commit_outcome_unknown``. A caller that hand-rolls its own handling
#: should treat a proposal as not committed on one of these and on
#: nothing else.
NOTHING_RECORDED_CODES = PROPOSE_ERROR_CODES - {"commit_outcome_unknown"}

#: The codes a session error receipt can carry - the schema's
#: ``error_code``: a proposal's, and one for a request the session does
#: not know.
SESSION_ERROR_CODES = PROPOSE_ERROR_CODES | {"unknown_operation"}

#: Which kernel error a ``kernel_error`` was - the schema's
#: ``kernel_error_kind``, which a test holds this set to. Match on the
#: kind, never on the message beside it.
KERNEL_ERROR_KINDS = frozenset(
    {
        "unbound_variable",
        "type_mismatch",
        "value_of_zero_matches",
        "value_of_multiple_matches",
        "unbound_actor",
        "unbound_decision_time",
        "pre_state_unavailable",
        "subject_source_exhausted",
        "division_by_zero",
        "round_quantum_not_positive",
        "period_span_not_positive",
        "period_index_not_whole",
        "arith_out_of_range",
        "empty_extremum",
        "unknown_definition",
        "claim_kind_mismatch",
        "intent_kind_mismatch",
        "argument_kind_mismatch",
        "argument_row_mismatch",
    }
)


def _kernel_kind(data: _Fields, code: str) -> str | None:
    """The ``kind`` a ``kernel_error`` must carry; every other code
    carries none."""
    if code == "kernel_error":
        return data.member("kind", KERNEL_ERROR_KINDS)
    if "kind" in data:
        raise EnvelopeError(f"a `{code}` error carries no kind, got {data.raw('kind')!r}")
    return None


def _refused_parameter(data: _Fields, code: str) -> str | None:
    """The ``parameter`` an ``invalid_arguments`` may name; every other
    code carries none."""
    if "parameter" not in data:
        return None
    if code != "invalid_arguments":
        raise EnvelopeError(
            f"a `{code}` error names no parameter, got {data.raw('parameter')!r}"
        )
    return data.text("parameter")


@dataclass(frozen=True)
class RequestError:
    """The error object a one-shot ``propose`` or ``transact`` prints when
    the request as a whole failed, and the object a batch prints when it
    was refused before its first row. It is the binary's own statement;
    the client never infers one."""

    code: str
    error: str
    #: Which kernel error, on a ``kernel_error`` only.
    kind: str | None = None
    #: The one request key an ``invalid_arguments`` points at, when the
    #: binary could name one. Where decoding failed, never why a rule
    #: refused a valid value.
    parameter: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> RequestError:
        data = _strict(
            "request error", payload, {"code", "error", "status"}, {"kind", "parameter"}
        )
        data.constant("status", "error")
        code = data.member("code", PROPOSE_ERROR_CODES)
        return cls(
            code=code,
            error=data.text("error"),
            kind=_kernel_kind(data, code),
            parameter=_refused_parameter(data, code),
        )


@dataclass(frozen=True)
class SessionErrorReceipt:
    """A per-request session failure with its stable ``code`` - the
    field a caller consults to decide whether re-submitting is safe
(``serialization_failure`` and ``deadlock_detected`` are the
    re-submittable codes)."""

    code: str
    error: str
    row: int
    #: Which kernel error, on a ``kernel_error`` only.
    kind: str | None = None
    #: As on ``RequestError``.
    parameter: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> SessionErrorReceipt:
        data = _strict(
            "session error receipt",
            payload,
            {"code", "error", "row", "status"},
            {"kind", "parameter"},
        )
        data.constant("status", "error")
        code = data.member("code", SESSION_ERROR_CODES)
        return cls(
            code=code,
            error=data.text("error"),
            row=data.integer("row", minimum=1),
            kind=_kernel_kind(data, code),
            parameter=_refused_parameter(data, code),
        )


@dataclass(frozen=True)
class BatchError:
    """A row that could not be proposed, with the same stable ``code``
    set a session error receipt carries."""

    code: str
    error: str
    #: Which kernel error, on a ``kernel_error`` only.
    kind: str | None = None
    #: As on ``RequestError``.
    parameter: str | None = None


@dataclass(frozen=True)
class BatchReceipt:
    row: int
    outcome: Committed | Rejected | BatchError

    @classmethod
    def from_json(cls, payload: object) -> BatchReceipt:
        if not isinstance(payload, dict) or "row" not in payload:
            raise EnvelopeError(f"not a batch receipt: {payload!r}")
        row = _Fields("batch receipt", payload).integer("row", minimum=1)
        body = {k: v for k, v in payload.items() if k != "row"}
        if body.get("status") == "error":
            data = _strict(
                "batch error receipt", body, {"status", "code", "error"}, {"kind", "parameter"}
            )
            code = data.member("code", PROPOSE_ERROR_CODES)
            error = BatchError(
                code=code,
                error=data.text("error"),
                kind=_kernel_kind(data, code),
                parameter=_refused_parameter(data, code),
            )
            return cls(row=row, outcome=error)
        return cls(row=row, outcome=parse_run_outcome(body))


@dataclass(frozen=True)
class RejectionRow:
    """One refused proposal, from `inspect rejections`.

    An operational floor, not a ledger: this log is at-most-once and audit
    is the only legitimacy-grade record, so treat a row as a lead to follow
    rather than proof a refusal happened exactly this way.
    """

    rejection_id: str
    transformation_name: str
    arguments: list[object]
    actor: str
    kind: str
    rule: str
    reason: str
    rejected_at: datetime
    invariant_version: int | None = None
    # The values the refused rule was reading. None when the kernel could
    # not pin the failure to one iteration, and for rows written before the
    # column existed - so absence means "not captured", never "captured
    # nothing".
    witness: list[WitnessBinding] | None = None
    # The comparison the refusal blamed. None when it blamed none, could
    # not evaluate it, or the row predates the column.
    compared: Compared | None = None
    compared_branches: list[Compared] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> RejectionRow:
        data = _strict(
            "rejection row",
            payload,
            {
                "rejection_id",
                "transformation_name",
                "arguments",
                "actor",
                "kind",
                "rule",
                "reason",
                "rejected_at",
            },
            {"invariant_version", "witness", "compared", "compared_branches"},
        )
        kind = data.member("kind", {"invariant", "require", "bind", "emit"})
        # Only an invariant refusal has a version, and it always has one. A
        # gate refusal carrying one is a serializer regression, not a row -
        # so it raises here rather than becoming a model nobody can trust.
        if (kind == "invariant") != ("invariant_version" in data):
            raise EnvelopeError(
                f"rejection row: kind {kind!r} and invariant_version disagree in {payload!r}"
            )
        _one_blame(data)
        return cls(
            rejection_id=data.text("rejection_id"),
            transformation_name=data.text("transformation_name"),
            arguments=data.array("arguments", _tagged_item),
            actor=data.actor("actor"),
            kind=kind,
            rule=data.text("rule"),
            reason=data.text("reason"),
            rejected_at=data.timestamp("rejected_at"),
            invariant_version=data.optional_integer("invariant_version"),
            witness=(
                data.array("witness", WitnessBinding.from_json, non_empty=True)
                if "witness" in data
                else None
            ),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
        )


@dataclass(frozen=True)
class OutboxRow:
    intent_id: str
    transition_id: str
    intent_type: str
    arguments: list[object]
    idempotency_key: str
    status: str
    attempt_count: int
    enqueued_at: datetime
    last_attempt_at: datetime | None
    delivered_at: datetime | None
    failed_at: datetime | None
    failure_reason: str | None
    next_attempt_at: datetime | None
    compensation_transition_id: str | None
    locked_by: str | None
    lock_expires_at: datetime | None
    lease_count: int

    @classmethod
    def from_json(cls, payload: object) -> OutboxRow:
        data = _strict(
            "outbox row",
            payload,
            {
                "intent_id",
                "transition_id",
                "intent_type",
                "arguments",
                "idempotency_key",
                "status",
                "attempt_count",
                "enqueued_at",
                "last_attempt_at",
                "delivered_at",
                "failed_at",
                "failure_reason",
                "next_attempt_at",
                "compensation_transition_id",
                "locked_by",
                "lock_expires_at",
                "lease_count",
            },
        )
        return cls(
            intent_id=data.text("intent_id"),
            transition_id=data.text("transition_id"),
            intent_type=data.text("intent_type"),
            arguments=data.array("arguments", _tagged_item),
            idempotency_key=data.text("idempotency_key"),
            status=data.text("status"),
            attempt_count=data.integer("attempt_count"),
            enqueued_at=data.timestamp("enqueued_at"),
            last_attempt_at=data.nullable_timestamp("last_attempt_at"),
            delivered_at=data.nullable_timestamp("delivered_at"),
            failed_at=data.nullable_timestamp("failed_at"),
            failure_reason=data.nullable_text("failure_reason"),
            next_attempt_at=data.nullable_timestamp("next_attempt_at"),
            compensation_transition_id=data.nullable_text("compensation_transition_id"),
            locked_by=data.nullable_text("locked_by"),
            lock_expires_at=data.nullable_timestamp("lock_expires_at"),
            lease_count=data.integer("lease_count", minimum=0),
        )


def parse_outbox_claim(payload: object) -> OutboxRow | None:
    row = _strict("outbox claim", payload, {"row"}).raw("row")
    return None if row is None else OutboxRow.from_json(row)


@dataclass(frozen=True)
class OutboxUpdate:
    status: str

    @property
    def applied(self) -> bool:
        return self.status == "applied"

    @classmethod
    def from_json(cls, payload: object) -> OutboxUpdate:
        data = _strict("outbox update", payload, {"status"})
        return cls(status=data.member("status", {"applied", "lease_lost"}))


@dataclass(frozen=True)
class AuditedInvariantCheck:
    """One active invariant the transition was admitted under: name
    plus the version active at commit time. Discharged because the
    change could not affect it, because every affected case satisfied
    it, or because the whole invariant held."""

    name: str
    version: int

    @classmethod
    def from_json(cls, payload: object) -> AuditedInvariantCheck:
        data = _strict("audited invariant check", payload, {"name", "version"})
        return cls(name=data.text("name"), version=data.integer("version", minimum=1))


_AUDIT_ROW_KEYS = {
    "transition_id",
    "transformation_name",
    "arguments",
    "actor",
    "invariant_epoch",
    "invariants_checked",
    "asserted_claims",
    "retracted_claims",
    "emitted_intents",
    "committed_at",
}

_AUDIT_ROW_OPTIONAL_KEYS = {
    "attestation",
    "parameters",
    "model_hash",
    "semantics_version",
    "drawn_subjects",
    "audit_order",
    "act_ordinal",
    "ordered_at",
    "operations",
}

_ORDERING_KEYS = ("audit_order", "act_ordinal", "ordered_at", "operations")


def _parameters_of(data: _Fields) -> list[str] | None:
    """The stamped parameter names, held to the shapes a row can have:
    names are strings (leaf-covered evidence, never coerced), only an
    attested row carries them, and there is one per argument."""
    if "parameters" not in data:
        return None
    names = data.texts("parameters")
    if "attestation" not in data:
        raise EnvelopeError("an audit row carries parameter names but no attestation")
    arguments = data.raw("arguments")
    if not isinstance(arguments, list) or len(names) != len(arguments):
        raise EnvelopeError(
            f"an audit row carries {len(names)} parameter names for "
            f"{len(arguments) if isinstance(arguments, list) else '?'} arguments"
        )
    return names


def _model_hash_of(data: _Fields) -> str | None:
    """The programme hash a row names, only on a row that also carries an
    attestation and parameter names."""
    if "model_hash" not in data:
        return None
    hash_ = _hash(data, "model_hash")
    if "attestation" not in data or "parameters" not in data:
        raise EnvelopeError(
            "an audit row carries a model hash without an attestation and parameter names"
        )
    return hash_


def _semantics_version_of(data: _Fields) -> int | None:
    """The semantics version a row names, held to its shape: an integer in
    the u32 range from 1, only on a row that also names its programme."""
    if "semantics_version" not in data:
        return None
    version = data.integer("semantics_version", minimum=1)
    if version > 0xFFFFFFFF:
        raise data.fail("semantics_version", "within the u32 range")
    if "model_hash" not in data:
        raise EnvelopeError("an audit row carries a semantics version without a model hash")
    return version


def _drawn_subjects_of(data: _Fields) -> list[str] | None:
    """The subjects a row records its act drawing, in order: strings,
    possibly none, only on a row that also names its semantics."""
    if "drawn_subjects" not in data:
        return None
    drawn = data.texts("drawn_subjects")
    if "semantics_version" not in data:
        raise EnvelopeError("an audit row records drawn subjects without a semantics version")
    return drawn


@dataclass(frozen=True)
class Operation:
    """One row operation a commit performed on the claims table: ``del``,
    ``ins``, or ``noop`` (an insert that found the claim already present).
    On the activation record's baseline, each insert names in
    ``asserted_in`` the transition that admitted the claim."""

    op: str
    predicate: str
    args: list[object]
    asserted_in: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> Operation:
        data = _strict("audit operation", payload, {"op", "predicate", "args"}, {"asserted_in"})
        return cls(
            op=data.member("op", {"del", "ins", "noop"}),
            predicate=data.text("predicate"),
            args=data.array("args", _tagged_item),
            asserted_in=data.optional_text("asserted_in"),
        )


@dataclass(frozen=True)
class Ordering:
    """A row's place in the log's canonical order and what its commit did:
    the order its transaction drew, the act's place within it, the ordered
    timestamp, and the operations. Rows from before the order existed
    carry none, and come first."""

    audit_order: int
    act_ordinal: int
    ordered_at: datetime
    operations: list[Operation]


def _ordering_of(data: _Fields) -> Ordering | None:
    """The four ordering fields together or none, only on a row that also
    records its draws."""
    present = [key in data for key in _ORDERING_KEYS]
    if not any(present):
        return None
    if not all(present):
        raise EnvelopeError("an audit row carries some of its ordering fields but not all")
    if "drawn_subjects" not in data:
        raise EnvelopeError("an audit row carries an order without drawn subjects")
    ordinal = data.integer("act_ordinal", minimum=0)
    if ordinal > 0x7FFFFFFF:
        raise data.fail("act_ordinal", "within the i32 range")
    return Ordering(
        audit_order=data.integer("audit_order", minimum=1),
        act_ordinal=ordinal,
        ordered_at=data.timestamp("ordered_at"),
        operations=data.array("operations", Operation.from_json),
    )


@dataclass(frozen=True)
class Attestation:
    """How the actor identity on an audit row was established. Gateway
    mode records which PostgreSQL-authenticated role asserted the
    actor; it proves who asserted, never that the named actor
    authorised anything. Migration mode records the role that ran the
    migration that wrote the activation record, the one row that carries
    it. Rows written before attestation existed carry none."""

    mode: str
    authenticated_by: str
    #: The role's OID when it asserted: which incarnation of the name, since
    #: a dropped role's name can be created again. ``None`` on rows written
    #: before it was recorded.
    authenticated_by_oid: int | None = None

    @classmethod
    def from_json(cls, payload: object) -> Attestation:
        data = _strict(
            "attestation", payload, {"mode", "authenticated_by"}, {"authenticated_by_oid"}
        )
        mode = data.member("mode", {"gateway", "migration"})
        oid = data.optional_integer("authenticated_by_oid", minimum=0)
        if oid is not None and oid > 0xFFFFFFFF:
            raise data.fail("authenticated_by_oid", "within the u32 range")
        if mode == "migration" and oid is None:
            raise data.fail("authenticated_by_oid", "present on a migration attestation")
        return cls(
            mode=mode,
            authenticated_by=data.text("authenticated_by"),
            authenticated_by_oid=oid,
        )


@dataclass(frozen=True)
class AuditRow:
    """One committed transition from the audit tail (`inspect
    audit`): who proposed what, which rules governed the admission,
    and what was asserted, retracted, and emitted. Claim and intent
    arrays carry decoded positional values; see `AuditRowNamed` for
    the field-keyed claim decode."""

    transition_id: str
    transformation_name: str
    arguments: list[object]
    actor: str
    invariant_epoch: int
    invariants_checked: list[AuditedInvariantCheck]
    asserted_claims: list[ClaimInstance]
    retracted_claims: list[ClaimInstance]
    emitted_intents: list[IntentInstance]
    committed_at: datetime
    attestation: Attestation | None = None
    # The transformation's parameter names in declaration order, one
    # per argument, as the writer stamped them: the row's own signature,
    # readable after the act is retired. None on rows from before names
    # were stamped.
    parameters: list[str] | None = None
    # The canonical hash of the whole programme that admitted the row, as
    # `morpholog hash` prints it. None on rows from before it was stamped.
    model_hash: str | None = None
    # The version of the kernel's semantics that decided the row. None on
    # rows from before it was stamped.
    semantics_version: int | None = None
    # The subjects the act drew from `new Subject()`, in draw order; empty
    # when it drew none. None on rows from before draws were recorded.
    drawn_subjects: list[str] | None = None
    # The row's place in the canonical order and its commit's operations.
    # None on rows from before the order existed.
    ordering: Ordering | None = None

    @classmethod
    def from_json(cls, payload: object) -> AuditRow:
        data = _strict("audit row", payload, _AUDIT_ROW_KEYS, optional=_AUDIT_ROW_OPTIONAL_KEYS)
        return cls(
            transition_id=data.text("transition_id"),
            transformation_name=data.text("transformation_name"),
            arguments=data.array("arguments", _tagged_item),
            actor=data.actor("actor"),
            invariant_epoch=data.integer("invariant_epoch"),
            invariants_checked=data.array("invariants_checked", AuditedInvariantCheck.from_json),
            asserted_claims=data.array("asserted_claims", ClaimInstance.from_json),
            retracted_claims=data.array("retracted_claims", ClaimInstance.from_json),
            emitted_intents=data.array("emitted_intents", IntentInstance.from_json),
            committed_at=data.timestamp("committed_at"),
            attestation=data.optional_nested("attestation", Attestation.from_json),
            parameters=_parameters_of(data),
            model_hash=_model_hash_of(data),
            semantics_version=_semantics_version_of(data),
            drawn_subjects=_drawn_subjects_of(data),
            ordering=_ordering_of(data),
        )


@dataclass(frozen=True)
class AuditRowNamed:
    """`AuditRow` with the asserted/retracted claims decoded by
    declared field name (the `--named` tail). `arguments` and
    `emitted_intents` stay positional - they belong to the
    transformation/intent vocabularies, not predicate declarations."""

    transition_id: str
    transformation_name: str
    arguments: list[object]
    actor: str
    invariant_epoch: int
    invariants_checked: list[AuditedInvariantCheck]
    asserted_claims: list[NamedClaim]
    retracted_claims: list[NamedClaim]
    emitted_intents: list[IntentInstance]
    committed_at: datetime
    attestation: Attestation | None = None
    # The transformation's parameter names in declaration order, one
    # per argument, as the writer stamped them: the row's own signature,
    # readable after the act is retired. None on rows from before names
    # were stamped.
    parameters: list[str] | None = None
    # The canonical hash of the whole programme that admitted the row, as
    # `morpholog hash` prints it. None on rows from before it was stamped.
    model_hash: str | None = None
    # The version of the kernel's semantics that decided the row. None on
    # rows from before it was stamped.
    semantics_version: int | None = None
    # The subjects the act drew from `new Subject()`, in draw order; empty
    # when it drew none. None on rows from before draws were recorded.
    drawn_subjects: list[str] | None = None
    # The row's place in the canonical order and its commit's operations.
    # None on rows from before the order existed.
    ordering: Ordering | None = None

    @classmethod
    def from_json(cls, payload: object) -> AuditRowNamed:
        data = _strict("named audit row", payload, _AUDIT_ROW_KEYS, optional=_AUDIT_ROW_OPTIONAL_KEYS)
        return cls(
            transition_id=data.text("transition_id"),
            transformation_name=data.text("transformation_name"),
            arguments=data.array("arguments", _tagged_item),
            actor=data.actor("actor"),
            invariant_epoch=data.integer("invariant_epoch"),
            invariants_checked=data.array("invariants_checked", AuditedInvariantCheck.from_json),
            asserted_claims=data.array("asserted_claims", NamedClaim.from_json),
            retracted_claims=data.array("retracted_claims", NamedClaim.from_json),
            emitted_intents=data.array("emitted_intents", IntentInstance.from_json),
            committed_at=data.timestamp("committed_at"),
            attestation=data.optional_nested("attestation", Attestation.from_json),
            parameters=_parameters_of(data),
            model_hash=_model_hash_of(data),
            semantics_version=_semantics_version_of(data),
            drawn_subjects=_drawn_subjects_of(data),
            ordering=_ordering_of(data),
        )


@dataclass(frozen=True)
class InvariantCoverage:
    """Coverage of one invariant: did its condition ever match, and
    did it ever refuse a real proposal? The verdicts, strongest
    first - `constrained` (refused at least one proposal, per the
    operational rejection log; a floor, not a census), `fired`,
    `never_fired` (its condition never matched anything), `always_on`
    (a prohibition with no recorded refusals yet)."""

    invariant: str
    verdict: str
    transitions_fired: int
    from_clause: str | None = None
    first_fired: str | None = None
    last_fired: str | None = None
    proposals_refused: int = 0
    first_refused: str | None = None
    last_refused: str | None = None
    not_in_programme: bool = False

    @classmethod
    def from_json(cls, payload: object) -> InvariantCoverage:
        data = _strict(
            "invariant coverage",
            payload,
            {"invariant", "verdict", "transitions_fired"},
            {
                "from",
                "first_fired",
                "last_fired",
                "proposals_refused",
                "first_refused",
                "last_refused",
                "not_in_programme",
            },
        )
        return cls(
            invariant=data.text("invariant"),
            verdict=data.member("verdict", {"constrained", "fired", "never_fired", "always_on"}),
            transitions_fired=data.integer("transitions_fired", minimum=0),
            # `from` is a Python keyword; the wire name maps to
            # `from_clause` on this side only.
            from_clause=data.optional_text("from"),
            first_fired=data.optional_text("first_fired"),
            last_fired=data.optional_text("last_fired"),
            proposals_refused=data.optional_integer("proposals_refused", minimum=1) or 0,
            first_refused=data.optional_text("first_refused"),
            last_refused=data.optional_text("last_refused"),
            not_in_programme="not_in_programme" in data and data.flag("not_in_programme"),
        )


@dataclass(frozen=True)
class RefusalCause:
    """The refusals of one transformation by one rule. ``kind`` is
    ``require``, ``bind`` or ``invariant``. For a gate, ``rule`` is its
    name, or its rendered expression if it had none; the rejection log
    does not record which."""

    kind: str
    rule: str
    proposals_refused: int

    @classmethod
    def from_json(cls, payload: object) -> RefusalCause:
        data = _strict("refusal cause", payload, {"kind", "rule", "proposals_refused"})
        return cls(
            kind=data.member("kind", {"require", "bind", "emit", "invariant"}),
            rule=data.text("rule"),
            proposals_refused=data.integer("proposals_refused", minimum=1),
        )


@dataclass(frozen=True)
class TransformationUsage:
    """``refusals`` breaks ``proposals_refused`` down by kind and rule,
    as recorded under this transformation's name."""

    transformation: str
    transitions: int
    first: str | None = None
    last: str | None = None
    proposals_refused: int = 0
    refusals: list[RefusalCause] = field(default_factory=list)
    not_in_programme: bool = False

    @classmethod
    def from_json(cls, payload: object) -> TransformationUsage:
        data = _strict(
            "transformation usage",
            payload,
            {"transformation", "transitions"},
            {"first", "last", "proposals_refused", "refusals", "not_in_programme"},
        )
        return cls(
            transformation=data.text("transformation"),
            transitions=data.integer("transitions", minimum=0),
            first=data.optional_text("first"),
            last=data.optional_text("last"),
            proposals_refused=data.optional_integer("proposals_refused", minimum=1) or 0,
            refusals=data.optional_array("refusals", RefusalCause.from_json, non_empty=True),
            not_in_programme="not_in_programme" in data and data.flag("not_in_programme"),
        )


@dataclass(frozen=True)
class CoverageReport:
    """Which rules have ever actually done work - and which have
    demonstrably refused - over replayed committed history plus the
    operational rejection log."""

    program: str
    transitions_replayed: int
    rejections_replayed: int
    invariants: list[InvariantCoverage]
    transformations: list[TransformationUsage]

    @classmethod
    def from_json(cls, payload: object) -> CoverageReport:
        data = _strict(
            "coverage report",
            payload,
            {
                "program",
                "transitions_replayed",
                "rejections_replayed",
                "invariants",
                "transformations",
            },
        )
        return cls(
            program=data.text("program"),
            transitions_replayed=data.integer("transitions_replayed", minimum=0),
            rejections_replayed=data.integer("rejections_replayed", minimum=0),
            invariants=data.array("invariants", InvariantCoverage.from_json),
            transformations=data.array("transformations", TransformationUsage.from_json),
        )


_DECLARATION_KINDS = frozenset(
    {"predicate", "intent", "definition", "invariant", "transformation", "derived"}
)


@dataclass(frozen=True)
class DiagnosticSubject:
    """The declaration a finding concerns."""

    kind: str
    name: str

    @classmethod
    def from_json(cls, payload: object) -> DiagnosticSubject:
        data = _strict("diagnostic subject", payload, {"kind", "name"})
        return cls(
            kind=data.member("kind", _DECLARATION_KINDS),
            name=data.text("name"),
        )


@dataclass(frozen=True)
class Diagnostic:
    """One finding. ``code`` names its category and keeps its meaning across
    releases; new codes appear, so match the ones you know. ``code`` and
    ``subject`` together name a category within a declaration, not one
    occurrence of it. A finding with a source anchor names the file it
    points into, with offsets, line and column within that file."""

    severity: str
    code: str
    message: str
    subject: DiagnosticSubject | None = None
    file: str | None = None
    start: int | None = None
    end: int | None = None
    line: int | None = None
    column: int | None = None

    @classmethod
    def from_json(cls, payload: object) -> Diagnostic:
        data = _strict(
            "diagnostic",
            payload,
            {"severity", "code", "message"},
            {"subject", "file", "start", "end", "line", "column"},
        )
        return cls(
            severity=data.member("severity", {"error", "hint"}),
            code=data.text("code"),
            message=data.text("message"),
            subject=data.optional_nested("subject", DiagnosticSubject.from_json),
            file=data.optional_text("file"),
            start=data.optional_integer("start"),
            end=data.optional_integer("end"),
            line=data.optional_integer("line"),
            column=data.optional_integer("column"),
        )


_CHECK_ROUTES = frozenset({"compiled", "interpreted"})
_REFUSAL_KINDS = frozenset(
    {
        "construct",
        "comparison_domain",
        "argument_kind",
        "literal",
        "sum_shape",
        "comparison_shape",
        "disjunction_shape",
    }
)


@dataclass(frozen=True)
class CheckRefusal:
    """Why an invariant is interpreted: ``kind`` from a closed list, and
    the ``message`` that ``check -v`` prints."""

    kind: str
    message: str

    @classmethod
    def from_json(cls, payload: object) -> CheckRefusal:
        data = _strict("check refusal", payload, {"kind", "message"})
        return cls(kind=data.member("kind", _REFUSAL_KINDS), message=data.text("message"))


_CASE_KINDS = frozenset({"bound", "whole"})


@dataclass(frozen=True)
class CheckedCases:
    """The cases admission checks for one invariant: ``bound`` when the
    impact plan bounds every change the rule sees to the cases it
    touches, ``whole`` when some change checks the rule over the whole
    state, with ``because`` naming the construct responsible. A property
    of the plan, not of the route: an execution route may widen a bounded
    check on its own. Whole is a cost and a history to know about, not a
    mistake."""

    kind: str
    because: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> CheckedCases:
        data = _strict("checked cases", payload, {"kind"}, {"because"})
        kind = data.member("kind", _CASE_KINDS)
        if (kind == "whole") != ("because" in data):
            raise EnvelopeError(
                f"checked cases: a reason belongs to a whole verdict and only to one, "
                f"got {payload!r}"
            )
        return cls(kind=kind, because=data.optional_text("because"))


@dataclass(frozen=True)
class CheckedInvariant:
    """One invariant, the route the binary plans for it: ``compiled``
    (checked in SQL) or ``interpreted`` (checked by the kernel, with the
    refusal that kept it out of SQL), and the ``cases`` admission checks."""

    name: str
    route: str
    cases: CheckedCases
    refusal: CheckRefusal | None = None

    @classmethod
    def from_json(cls, payload: object) -> CheckedInvariant:
        data = _strict("checked invariant", payload, {"cases", "name", "route"}, {"refusal"})
        route = data.member("route", _CHECK_ROUTES)
        if (route == "interpreted") != ("refusal" in data):
            raise EnvelopeError(
                f"checked invariant: a refusal belongs to an interpreted invariant "
                f"and only to one, got {payload!r}"
            )
        return cls(
            name=data.text("name"),
            route=route,
            cases=data.nested("cases", CheckedCases.from_json),
            refusal=data.optional_nested("refusal", CheckRefusal.from_json),
        )


@dataclass(frozen=True)
class CheckReport:
    """The findings for one programme, and the route this binary plans for
    each invariant. ``invariants`` is ``None`` only when parsing or
    validation left no programme to plan; an empty list is a programme with
    no invariants. The route belongs to the programme and the binary
    together: another version may plan differently. ``parts`` lists the
    files of a programme in parts, in order, and is ``None`` for one
    file. ``identity`` is ``closed`` or ``open`` for the ``--database-url``
    deployment, and ``None`` without one."""

    file: str
    diagnostics: list[Diagnostic]
    invariants: list[CheckedInvariant] | None = None
    parts: list[str] | None = None
    identity: str | None = None

    @property
    def route(self) -> str | None:
        """``compiled``, ``interpreted`` or ``mixed`` over every invariant,
        as ``check -v`` says it; ``None`` when there is no plan. A
        programme with no invariants is ``compiled``, as the runtime
        treats it."""
        if self.invariants is None:
            return None
        routes = {i.route for i in self.invariants}
        if routes <= {"compiled"}:
            return "compiled"
        if routes == {"interpreted"}:
            return "interpreted"
        return "mixed"

    @classmethod
    def from_json(cls, payload: object) -> CheckReport:
        data = _strict(
            "check report",
            payload,
            {"file", "diagnostics"},
            {"identity", "invariants", "parts"},
        )
        return cls(
            file=data.text("file"),
            diagnostics=data.array("diagnostics", Diagnostic.from_json),
            invariants=(
                data.array("invariants", CheckedInvariant.from_json)
                if "invariants" in data
                else None
            ),
            parts=data.texts("parts") if "parts" in data else None,
            identity=(
                data.member("identity", IDENTITIES) if "identity" in data else None
            ),
        )


@dataclass(frozen=True)
class HashReport:
    """The rules-identity hash of a programme, from the binary reporting
    it. A pinned client compares both against its own stamps."""

    program: str
    hash: str
    morpholog_version: str

    @classmethod
    def from_json(cls, payload: object) -> HashReport:
        data = _strict("hash report", payload, {"program", "hash", "morpholog_version"})
        return cls(
            program=data.text("program"),
            hash=_hash(data, "hash"),
            morpholog_version=data.text("morpholog_version"),
        )


@dataclass(frozen=True)
class Guarantee:
    """One invariant and the state it rules out. ``forbids`` is set for a
    ``not(...)`` rule, ``from_clause`` for a rule generated from a
    declaration clause; each is ``None`` otherwise."""

    invariant: str
    rule: str
    forbids: str | None = None
    from_clause: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> Guarantee:
        data = _strict("guarantee", payload, {"invariant", "rule"}, {"forbids", "from"})
        return cls(
            invariant=data.text("invariant"),
            rule=data.text("rule"),
            forbids=data.optional_text("forbids"),
            # `from` is a Python keyword; the wire name maps to
            # `from_clause` on this side only.
            from_clause=data.optional_text("from"),
        )


@dataclass(frozen=True)
class InvariantScore:
    """One invariant replayed over the whole history: whether it held of
    the state before the first transition, and the admitted transitions
    it would have refused."""

    invariant: str
    version: int
    initially_holds: bool
    would_refuse: int
    refused_transitions: list[str]

    @classmethod
    def from_json(cls, payload: object) -> InvariantScore:
        data = _strict(
            "invariant score",
            payload,
            {"invariant", "version", "initially_holds", "would_refuse", "refused_transitions"},
        )
        return cls(
            invariant=data.text("invariant"),
            version=data.integer("version", minimum=1),
            initially_holds=data.flag("initially_holds"),
            would_refuse=data.integer("would_refuse", minimum=0),
            refused_transitions=data.texts("refused_transitions"),
        )


@dataclass(frozen=True)
class SliceInvariantScore:
    """One invariant within one slice of a split replay."""

    invariant: str
    version: int
    would_refuse: int
    refused_transitions: list[str]

    @classmethod
    def from_json(cls, payload: object) -> SliceInvariantScore:
        data = _strict(
            "slice invariant score",
            payload,
            {"invariant", "version", "would_refuse", "refused_transitions"},
        )
        return cls(
            invariant=data.text("invariant"),
            version=data.integer("version", minimum=1),
            would_refuse=data.integer("would_refuse", minimum=0),
            refused_transitions=data.texts("refused_transitions"),
        )


@dataclass(frozen=True)
class SliceScore:
    transitions_replayed: int
    invariants: list[SliceInvariantScore]

    @classmethod
    def from_json(cls, payload: object) -> SliceScore:
        data = _strict("slice score", payload, {"transitions_replayed", "invariants"})
        return cls(
            transitions_replayed=data.integer("transitions_replayed", minimum=0),
            invariants=data.array("invariants", SliceInvariantScore.from_json),
        )


@dataclass(frozen=True)
class SplitBoundary:
    """The ``train_until`` asked for, and the last transition at or before
    it, which ends the training slice."""

    requested: str
    resolved_transition_id: str
    resolved_committed_at: datetime

    @classmethod
    def from_json(cls, payload: object) -> SplitBoundary:
        data = _strict(
            "split boundary",
            payload,
            {"requested", "resolved_transition_id", "resolved_committed_at"},
        )
        return cls(
            requested=data.text("requested"),
            resolved_transition_id=data.text("resolved_transition_id"),
            resolved_committed_at=data.timestamp("resolved_committed_at"),
        )


@dataclass(frozen=True)
class ScoreSplit:
    boundary: SplitBoundary
    train: SliceScore
    test: SliceScore

    @classmethod
    def from_json(cls, payload: object) -> ScoreSplit:
        data = _strict("score split", payload, {"boundary", "train", "test"})
        return cls(
            boundary=data.nested("boundary", SplitBoundary.from_json),
            train=data.nested("train", SliceScore.from_json),
            test=data.nested("test", SliceScore.from_json),
        )


@dataclass(frozen=True)
class ScoreReport:
    """What the programme's invariants would have refused in a history the
    ledger already admitted. Evidence for a deployment decision, not the
    decision: gates are not scored. ``split`` is ``None`` unless the
    replay was split with ``train_until``."""

    score_format_version: int
    semantics: str
    program: str
    program_hash: str
    transitions_replayed: int
    invariants: list[InvariantScore]
    split: ScoreSplit | None = None

    @classmethod
    def from_json(cls, payload: object) -> ScoreReport:
        data = _strict(
            "score report",
            payload,
            {
                "score_format_version",
                "semantics",
                "program",
                "program_hash",
                "transitions_replayed",
                "invariants",
            },
            {"split"},
        )
        return cls(
            score_format_version=data.integer("score_format_version", minimum=1),
            semantics=data.text("semantics"),
            program=data.text("program"),
            program_hash=_hash(data, "program_hash"),
            transitions_replayed=data.integer("transitions_replayed", minimum=0),
            invariants=data.array("invariants", InvariantScore.from_json),
            split=data.optional_nested("split", ScoreSplit.from_json),
        )




def _non_empty(data: _Fields, key: str, items: list[_T]) -> list[_T]:
    if not items:
        raise data.fail(key, "a non-empty list (absent, never empty)")
    return items

_REHEARSAL_CLASSES = frozenset(
    {"different_delta", "would_reject", "would_error", "unreplayable"}
)
_REHEARSAL_REFUSAL_KINDS = frozenset({"require", "bind", "emit", "invariant"})
_REHEARSAL_UNREPLAYABLE = frozenset({"no_such_act", "arity", "draws"})


@dataclass(frozen=True)
class RehearsalEffect:
    """What one admission changed against the prefix state, and what it
    emitted, in order."""

    asserted: list[ClaimInstance]
    retracted: list[ClaimInstance]
    emitted: list[IntentInstance]

    @classmethod
    def from_json(cls, payload: object) -> RehearsalEffect:
        data = _strict("rehearsal effect", payload, {"asserted", "retracted", "emitted"})
        return cls(
            asserted=data.array("asserted", ClaimInstance.from_json),
            retracted=data.array("retracted", ClaimInstance.from_json),
            emitted=data.array("emitted", IntentInstance.from_json),
        )


@dataclass(frozen=True)
class RehearsalRow:
    """A recorded proposal the candidate does not decide the same way.
    ``klass`` is ``different_delta`` (``recorded`` and ``candidate``
    effects), ``would_reject`` (``rule``, ``kind``, ``witness`` absent when
    no binding was pinned, ``compared`` when a comparison failed),
    ``would_error`` (``error``, and ``kind`` the kernel error's name from
    ``KERNEL_ERROR_KINDS``) or ``unreplayable`` (``because``, one of
    ``no_such_act``, ``arity`` and ``draws``, with the prose ``reason``).
    ``model_hash`` is the programme that admitted the row and
    ``semantics_version`` the semantics, each ``None`` on rows written
    before it was recorded. A ``would_reject`` whose rule the admitting
    programme did not have is a rule newer than the row, not the same
    rule deciding differently."""

    transition_id: str
    transformation: str
    klass: str
    model_hash: str | None = None
    semantics_version: int | None = None
    recorded: RehearsalEffect | None = None
    candidate: RehearsalEffect | None = None
    rule: str | None = None
    kind: str | None = None
    witness: list[WitnessBinding] | None = None
    compared: Compared | None = None
    compared_branches: list[Compared] = field(default_factory=list)
    error: str | None = None
    because: str | None = None
    reason: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> RehearsalRow:
        base = {"transition_id", "transformation", "class"}
        head = _strict("rehearsal row", payload, base, _REHEARSAL_ROW_OPTIONAL)
        klass = head.member("class", _REHEARSAL_CLASSES)
        required, optional = _REHEARSAL_ROW_SHAPES[klass]
        data = _strict(
            f"rehearsal row ({klass})",
            payload,
            base | required,
            optional | {"model_hash", "semantics_version"},
        )
        _one_blame(data)
        return cls(
            transition_id=data.text("transition_id"),
            transformation=data.text("transformation"),
            klass=klass,
            model_hash=_hash(data, "model_hash") if "model_hash" in data else None,
            semantics_version=data.optional_integer("semantics_version", minimum=1),
            recorded=data.optional_nested("recorded", RehearsalEffect.from_json),
            candidate=data.optional_nested("candidate", RehearsalEffect.from_json),
            rule=data.optional_text("rule"),
            kind=(
                data.member(
                    "kind",
                    KERNEL_ERROR_KINDS if klass == "would_error" else _REHEARSAL_REFUSAL_KINDS,
                )
                if "kind" in data
                else None
            ),
            witness=(
                _non_empty(data, "witness", data.array("witness", WitnessBinding.from_json))
                if "witness" in data
                else None
            ),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
            error=data.optional_text("error"),
            because=(
                data.member("because", _REHEARSAL_UNREPLAYABLE) if "because" in data else None
            ),
            reason=data.optional_text("reason"),
        )


_REHEARSAL_ROW_SHAPES: dict[str, tuple[frozenset[str], frozenset[str]]] = {
    "different_delta": (frozenset({"recorded", "candidate"}), frozenset()),
    "would_reject": (
        frozenset({"rule", "kind"}),
        frozenset({"witness", "compared", "compared_branches"}),
    ),
    "would_error": (frozenset({"error", "kind"}), frozenset()),
    "unreplayable": (frozenset({"because", "reason"}), frozenset()),
}
_REHEARSAL_ROW_OPTIONAL = frozenset(
    {
        "model_hash",
        "semantics_version",
        "recorded",
        "candidate",
        "rule",
        "kind",
        "witness",
        "compared",
        "compared_branches",
        "error",
        "because",
        "reason",
    }
)


@dataclass(frozen=True)
class RuleRefusals:
    """The proposals one rule refused first; a proposal that would break
    several rules counts once, under the first."""

    rule: str
    kind: str
    would_refuse: int
    refused_transitions: list[str]

    @classmethod
    def from_json(cls, payload: object) -> RuleRefusals:
        data = _strict(
            "rule refusals", payload, {"rule", "kind", "would_refuse", "refused_transitions"}
        )
        return cls(
            rule=data.text("rule"),
            kind=data.member("kind", _REHEARSAL_REFUSAL_KINDS),
            would_refuse=data.integer("would_refuse", minimum=0),
            refused_transitions=data.texts("refused_transitions"),
        )


@dataclass(frozen=True)
class RehearsalUnreplayable:
    """The unreplayable rows by cause; the three sum to ``unreplayable``."""

    no_such_act: int
    arity: int
    draws: int

    @classmethod
    def from_json(cls, payload: object) -> RehearsalUnreplayable:
        keys = {"no_such_act", "arity", "draws"}
        data = _strict("unreplayable totals", payload, keys)
        return cls(**{k: data.integer(k, minimum=0) for k in keys})


@dataclass(frozen=True)
class RehearsalTotals:
    same: int
    different_delta: int
    would_reject: int
    would_error: int
    unreplayable: int
    unreplayable_because: RehearsalUnreplayable

    @classmethod
    def from_json(cls, payload: object) -> RehearsalTotals:
        counts = {"same", "different_delta", "would_reject", "would_error", "unreplayable"}
        data = _strict("rehearsal totals", payload, counts | {"unreplayable_because"})
        return cls(
            **{k: data.integer(k, minimum=0) for k in counts},
            unreplayable_because=data.nested(
                "unreplayable_because", RehearsalUnreplayable.from_json
            ),
        )


@dataclass(frozen=True)
class BrokenRule:
    """One rule the record breaks, with one case that breaks it.
    ``witness`` is empty when the failure could be pinned to no bindings;
    ``error`` is the kernel's when the rule could not be evaluated."""

    rule: str
    witness: list[WitnessBinding] = field(default_factory=list)
    compared: Compared | None = None
    compared_branches: list[Compared] = field(default_factory=list)
    error: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> BrokenRule:
        data = _strict(
            "broken rule",
            payload,
            {"rule"},
            {"witness", "compared", "compared_branches", "error"},
        )
        return cls(
            rule=data.text("rule"),
            witness=data.optional_array("witness", WitnessBinding.from_json, non_empty=True),
            compared=data.optional_nested("compared", Compared.from_json),
            compared_branches=data.optional_array(
                "compared_branches", Compared.from_json, non_empty=True
            ),
            error=data.optional_text("error"),
        )


@dataclass(frozen=True)
class FinalRecord:
    """The record as its last row leaves it, judged whole: the candidate's
    rules it breaks. A proposal is checked over the cases it touches, so a
    case broken earlier can stand unnoticed. ``not_judged`` names the rules
    that read ``pre(...)``, which judge a change and not a record."""

    broken: list[BrokenRule]
    not_judged: list[str]

    @classmethod
    def from_json(cls, payload: object) -> FinalRecord:
        data = _strict("final record", payload, {"broken", "not_judged"})
        return cls(
            broken=data.array("broken", BrokenRule.from_json),
            not_judged=data.texts("not_judged"),
        )


@dataclass(frozen=True)
class RehearsalReport:
    """Every committed proposal re-decided under a candidate programme,
    each against the state the audit rows before it build in canonical
    order: ``contract`` names that, and it is not the snapshot a proposal
    saw under concurrent writers. The log holds admitted history only, so
    this says what the candidate would have refused, never what demand
    there was. ``differences`` lists every row not decided the same way;
    ``totals`` counts them all."""

    rehearsal_format_version: int
    contract: str
    program: str
    program_hash: str
    semantics_version: int
    transitions_replayed: int
    totals: RehearsalTotals
    refusals: list[RuleRefusals]
    differences: list[RehearsalRow]
    final_record: FinalRecord

    @classmethod
    def from_json(cls, payload: object) -> RehearsalReport:
        data = _strict(
            "rehearsal report",
            payload,
            {
                "rehearsal_format_version",
                "contract",
                "program",
                "program_hash",
                "semantics_version",
                "transitions_replayed",
                "totals",
                "refusals",
                "differences",
                "final_record",
            },
        )
        data.constant("contract", "canonical_audit_prefix_v1")
        return cls(
            rehearsal_format_version=data.integer("rehearsal_format_version", minimum=1),
            contract=data.text("contract"),
            program=data.text("program"),
            program_hash=_hash(data, "program_hash"),
            semantics_version=data.integer("semantics_version", minimum=1),
            transitions_replayed=data.integer("transitions_replayed", minimum=0),
            totals=data.nested("totals", RehearsalTotals.from_json),
            refusals=data.array("refusals", RuleRefusals.from_json),
            differences=data.array("differences", RehearsalRow.from_json),
            final_record=data.nested("final_record", FinalRecord.from_json),
        )

def _release(version: str) -> tuple[int, int, int] | None:
    """The three numbers of a plain release, or ``None`` for anything
    else, such as a pre-release."""
    found = re.fullmatch(r"([0-9]{1,9})\.([0-9]{1,9})\.([0-9]{1,9})", version)
    return (int(found[1]), int(found[2]), int(found[3])) if found else None


def _works_with(actual: str, expected: str) -> bool:
    """Whether a client that names ``expected`` works with this binary:
    the same minor release, that patch or a later one. A 0.0 release
    promises nothing to the next, and a pre-release to nothing, so there
    only the version itself will do."""
    have, need = _release(actual), _release(expected)
    if have is None or need is None or need[:2] == (0, 0):
        return actual == expected
    return have[:2] == need[:2] and have >= need


def version_skew(payload: object, expected: str, minimum: str | None = None) -> str | None:
    """Why the binary's version, as its envelope states it, will not do:
    this client does not work with it, or it is older than the
    ``minimum`` the deployment asks for. ``None`` when it will, or when
    the envelope states no version.

    Read before the strict parser, on purpose: a binary of another version
    may speak another protocol or carry a field this client does not know,
    and the version is the reason for that, so it is the diagnosis to give.
    The strict parser then still sees the whole object when the version
    will do; this reads one key and nothing else. An envelope that states no
    version is not evidence of any version, so it is left to the strict
    parser to refuse."""
    actual = payload.get("morpholog_version") if isinstance(payload, dict) else None
    if not isinstance(actual, str):
        return None
    if not _works_with(actual, expected):
        need = _release(expected)
        later = "" if need is None or need[:2] == (0, 0) else " and its later patches"
        return f"the binary is Morpholog {actual}; this client works with {expected}{later}"
    if minimum is not None:
        floor = _release(minimum)
        if floor is None:
            return f"MORPHOLOG_MIN_VERSION is {minimum!r}, not a version such as 0.1.2"
        # A pre-release comes before the release it is named for.
        numbers, dash, _ = actual.partition("-")
        have = _release(numbers)
        if have is None or have < floor or (dash and have == floor):
            return (
                f"the binary is Morpholog {actual}; MORPHOLOG_MIN_VERSION asks for "
                f"{minimum} or later"
            )
    return None


def predates_versioned_hash(payload: object) -> bool:
    """Whether a `hash` report is the exact shape every binary emitted
    before the report carried a version: the one legacy shape a
    generated client names as such rather than as drift."""
    return isinstance(payload, dict) and set(payload) == {"hash", "program"}


@dataclass(frozen=True)
class LeastPrivilege:
    """The `--least-privilege` floor as applied: the group roles, plus
    the membership grants only the operator can decide."""

    executor_role: str
    next_steps: tuple[str, ...]
    reader_role: str
    writer_role: str

    @classmethod
    def from_json(cls, payload: object) -> LeastPrivilege:
        data = _strict(
            "least privilege",
            payload,
            {"executor_role", "next_steps", "reader_role", "writer_role"},
        )
        return cls(
            executor_role=data.text("executor_role"),
            next_steps=tuple(data.texts("next_steps")),
            reader_role=data.text("reader_role"),
            writer_role=data.text("writer_role"),
        )


@dataclass(frozen=True)
class MigrationRef:
    version: int
    name: str

    @classmethod
    def from_json(cls, payload: object) -> MigrationRef:
        data = _strict("migration ref", payload, {"version", "name"})
        return cls(version=data.integer("version"), name=data.text("name"))


@dataclass(frozen=True)
class BelowBaseline:
    """A database an older release made. A binary of release `upgrade_with`
    must migrate it before this one can."""

    baseline: int
    upgrade_with: str
    # The newest migration the database records; None when it records none.
    recorded: int | None = None

    @classmethod
    def from_json(cls, payload: object) -> BelowBaseline:
        data = _strict(
            "below baseline", payload, {"baseline", "upgrade_with"}, {"recorded"}
        )
        return cls(
            baseline=data.integer("baseline"),
            upgrade_with=data.text("upgrade_with"),
            recorded=data.optional_integer("recorded"),
        )


@dataclass(frozen=True)
class MigrationReport:
    """What `migrate` found, and what it did about it."""

    recorded_version_before: int
    recorded_version_after: int
    binary_version: int
    applied: list[MigrationRef]
    pending: list[MigrationRef]
    # Recorded by the database and unknown to this binary: the database is
    # AHEAD, which is what a rollback to an older binary looks like.
    unknown: list[MigrationRef] = field(default_factory=list)
    # Set only when the database is older than the baseline. Nothing is
    # pending then, since this binary can apply nothing to it.
    below_baseline: BelowBaseline | None = None
    # Claims the table held twice: while migration 38 is pending, what it
    # would merge; after it ran, what it merged. `first` is the one kept.
    respelt: list[RespeltClaim] = field(default_factory=list)
    # The statements that drop the views still reading tables a pending
    # migration removes, in order. `migrate` applies nothing until then.
    drop_first: list[str] = field(default_factory=list)

    @property
    def is_current(self) -> bool:
        """Nothing outstanding, nothing unrecognised, and not below the
        baseline. What a deploy gate asks - and it is false for a database
        AHEAD of this binary too, which is when a green light would be most
        dangerous."""
        return not self.pending and not self.unknown and self.below_baseline is None

    @classmethod
    def from_json(cls, payload: object) -> MigrationReport:
        data = _strict(
            "migration report",
            payload,
            {"recorded_version_before", "recorded_version_after", "binary_version",
             "applied", "pending"},
            {"unknown", "below_baseline", "respelt", "drop_first"},
        )
        return cls(
            recorded_version_before=data.integer("recorded_version_before"),
            recorded_version_after=data.integer("recorded_version_after"),
            binary_version=data.integer("binary_version"),
            applied=data.array("applied", MigrationRef.from_json),
            pending=data.array("pending", MigrationRef.from_json),
            unknown=data.optional_array("unknown", MigrationRef.from_json),
            below_baseline=data.optional_nested("below_baseline", BelowBaseline.from_json),
            respelt=data.optional_array("respelt", RespeltClaim.from_json, non_empty=True),
            drop_first=data.optional_array(
                "drop_first",
                lambda item: _text("migration report.drop_first", item),
                non_empty=True,
            ),
        )


@dataclass(frozen=True)
class ProvisionedProgram:
    program: str
    hash: str

    @classmethod
    def from_json(cls, payload: object) -> ProvisionedProgram:
        data = _strict("provisioned program", payload, {"program", "hash"})
        return cls(program=data.text("program"), hash=data.text("hash"))


_INDEX_ACTIONS = frozenset(
    {"keep", "create", "repair_invalid", "satisfied_externally", "stale", "conflict"}
)
_STATISTICS_ACTIONS = frozenset({"keep", "create", "conflict", "stale"})


@dataclass(frozen=True)
class IndexNeed:
    """One part of a programme named in the call that needs an index: an
    invariant, or a transformation."""

    program: str
    kind: str
    name: str

    @classmethod
    def from_json(cls, payload: object) -> IndexNeed:
        data = _strict("index need", payload, {"program", "kind", "name"})
        return cls(
            program=data.text("program"),
            kind=data.member("kind", {"invariant", "transformation", "derived"}),
            name=data.text("name"),
        )


def _argument_position(value: object) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise EnvelopeError(f"positions: expected a position, got {value!r}")
    return value


@dataclass(frozen=True)
class ProvisionedIndex:
    """One index the call reconciled against the catalogue. ``detail`` is
    for an operator to read, not to decide on. ``needed_by`` covers the
    programmes named in the call only; one outside it is in
    ``required_by`` alone, so an empty ``needed_by`` does not mean the
    index is unneeded."""

    action: str
    name: str
    predicate: str
    positions: list[int]
    """The argument positions the index covers, in order."""
    required_by: list[str]
    needed_by: list[IndexNeed]
    detail: str = ""

    @classmethod
    def from_json(cls, payload: object) -> ProvisionedIndex:
        data = _strict(
            "provisioned index",
            payload,
            {"action", "name", "predicate", "positions", "required_by", "needed_by"},
            {"detail"},
        )
        return cls(
            action=data.member("action", _INDEX_ACTIONS),
            name=data.text("name"),
            predicate=data.text("predicate"),
            positions=data.array("positions", _argument_position, non_empty=True),
            required_by=data.texts("required_by"),
            needed_by=data.array("needed_by", IndexNeed.from_json),
            detail=data.optional_text("detail") or "",
        )


@dataclass(frozen=True)
class ProvisionedStatistics:
    """One statistics object Morpholog manages, the named programmes' or
    another's: an object is fully known from its positions."""

    action: str
    name: str
    positions: list[int]
    """The argument positions the object covers together, in order: one, or
    the fields of a unique key."""
    required_by: list[str]
    detail: str = ""

    @classmethod
    def from_json(cls, payload: object) -> ProvisionedStatistics:
        data = _strict(
            "provisioned statistics",
            payload,
            {"action", "name", "positions", "required_by"},
            {"detail"},
        )
        return cls(
            action=data.member("action", _STATISTICS_ACTIONS),
            name=data.text("name"),
            positions=data.array("positions", _argument_position, non_empty=True),
            required_by=data.texts("required_by"),
            detail=data.optional_text("detail") or "",
        )


@dataclass(frozen=True)
class RequiredElsewhere:
    """A managed index no named programme requires, protected from a prune
    by a programme outside the call. It says nothing about whether the
    index is still in the catalogue."""

    name: str
    required_by: list[str]

    @classmethod
    def from_json(cls, payload: object) -> RequiredElsewhere:
        data = _strict("required elsewhere", payload, {"name", "required_by"})
        required_by = data.array(
            "required_by", lambda item: _text("required elsewhere", item), non_empty=True
        )
        return cls(name=data.text("name"), required_by=required_by)


@dataclass(frozen=True)
class ProvisionedHistoryIndex:
    """With ``--history``: the audit log's index that history views and
    their lookups read through. A deployment's choice; no run prunes it."""

    action: str
    name: str
    detail: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> ProvisionedHistoryIndex:
        data = _strict("history index", payload, {"action", "name"}, optional={"detail"})
        return cls(
            action=data.member(
                "action",
                {"keep", "create", "repair_invalid", "satisfied_externally", "conflict"},
            ),
            name=data.text("name"),
            detail=data.optional_text("detail"),
        )


@dataclass(frozen=True)
class ProvisionReport:
    """What `provision indexes` planned and did, over every programme the
    call named."""

    applied: bool
    dry_run: bool
    prune: bool
    programs: list[ProvisionedProgram]
    indexes: list[ProvisionedIndex]
    statistics: list[ProvisionedStatistics]
    required_elsewhere: list[RequiredElsewhere]
    # Programmes outside the call with a recorded requirement whose
    # position is not known. While any, no statistics object is stale;
    # provisioning them again records it.
    positions_unknown_for: list[str]
    history: ProvisionedHistoryIndex | None = None

    @property
    def has_conflict(self) -> bool:
        """Something under Morpholog's own name has another definition. The
        run applied nothing and an operator has to look."""
        return (
            any(i.action == "conflict" for i in self.indexes)
            or any(s.action == "conflict" for s in self.statistics)
            or (self.history is not None and self.history.action == "conflict")
        )

    @property
    def is_current(self) -> bool:
        """Nothing is outstanding: every index is kept or satisfied by
        another, every statistics object kept. What `provision indexes
        --check` passes.

        It reads the plan, not the result: an applying run reports what it
        did, so its actions read `create` and this is false straight after
        a successful apply. Gate an applying run on `applied` and not
        `has_conflict`, and a check run on this."""
        return (
            all(i.action in ("keep", "satisfied_externally") for i in self.indexes)
            and all(s.action == "keep" for s in self.statistics)
            and (self.history is None or self.history.action in ("keep", "satisfied_externally"))
        )

    @property
    def pruned(self) -> list[str]:
        """What this run dropped: every stale index and statistics object,
        when it applied under prune."""
        if not (self.applied and self.prune):
            return []
        return [i.name for i in self.indexes if i.action == "stale"] + [
            s.name for s in self.statistics if s.action == "stale"
        ]

    @classmethod
    def from_json(cls, payload: object) -> ProvisionReport:
        data = _strict(
            "provision report",
            payload,
            {"applied", "dry_run", "prune", "programs", "indexes", "statistics",
             "required_elsewhere", "positions_unknown_for"},
            optional={"history"},
        )
        return cls(
            applied=data.flag("applied"),
            dry_run=data.flag("dry_run"),
            prune=data.flag("prune"),
            programs=data.array("programs", ProvisionedProgram.from_json, non_empty=True),
            indexes=data.array("indexes", ProvisionedIndex.from_json),
            statistics=data.array("statistics", ProvisionedStatistics.from_json),
            required_elsewhere=data.array("required_elsewhere", RequiredElsewhere.from_json),
            positions_unknown_for=data.texts("positions_unknown_for"),
            history=data.optional_nested("history", ProvisionedHistoryIndex.from_json),
        )


@dataclass(frozen=True)
class InitReport:
    status: str
    schema: str
    least_privilege: LeastPrivilege | None = None

    @classmethod
    def from_json(cls, payload: object) -> InitReport:
        data = _strict(
            "init report", payload, {"status", "schema"}, optional={"least_privilege"}
        )
        data.constant("schema", "morpholog")
        return cls(
            status=data.member("status", {"initialised", "already-initialised"}),
            schema="morpholog",
            least_privilege=data.optional_nested("least_privilege", LeastPrivilege.from_json),
        )


@dataclass(frozen=True)
class RefreshSnapshotsReport:
    """What `refresh snapshots` kept: one snapshot after every `every`
    rows of the audit log. A cache for as-of reads, never evidence;
    `latest` is absent when none is kept."""

    built: int
    every: int
    kept: int
    removed: int
    latest: str | None = None

    @classmethod
    def from_json(cls, payload: object) -> RefreshSnapshotsReport:
        data = _strict(
            "refresh snapshots report",
            payload,
            {"built", "every", "kept", "removed"},
            {"latest"},
        )
        return cls(
            built=data.integer("built", minimum=0),
            every=data.integer("every", minimum=1),
            kept=data.integer("kept", minimum=0),
            removed=data.integer("removed", minimum=0),
            latest=data.optional_text("latest"),
        )


# ------------------------------------------------------------
# Tamper-evidence: verify / checkpoint / evidence pack.
# ------------------------------------------------------------


@dataclass(frozen=True)
class ReplayConsistent:
    """Replaying the audit log reproduces the claims table exactly."""

    transitions: int
    claims: int

    @classmethod
    def from_json(cls, payload: object) -> ReplayConsistent:
        data = _strict("consistent replay", payload, {"status", "transitions", "claims"})
        data.constant("status", "consistent")
        return cls(transitions=data.integer("transitions"), claims=data.integer("claims"))


@dataclass(frozen=True)
class ReplayIndeterminate:
    """Everything holds except the legacy history, written before the log
    had one order: replayed from what it proposed, it does not reach the
    activation baseline. Uncertainty about that history, not evidence of
    tampering, and it does not pass. Each claim carries the transition
    that side says admitted it, so a claim both sides hold but attribute
    differently is in both lists."""

    transitions: int
    claims: int
    legacy_only_in_baseline: list[ClaimRead]
    legacy_only_in_replay: list[ClaimRead]
    respelt: list[RespeltClaim] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> ReplayIndeterminate:
        data = _strict(
            "indeterminate replay",
            payload,
            {
                "status",
                "transitions",
                "claims",
                "legacy_only_in_baseline",
                "legacy_only_in_replay",
            },
            {"respelt"},
        )
        data.constant("status", "indeterminate")
        return cls(
            transitions=data.integer("transitions"),
            claims=data.integer("claims"),
            legacy_only_in_baseline=data.array("legacy_only_in_baseline", ClaimRead.from_json),
            legacy_only_in_replay=data.array("legacy_only_in_replay", ClaimRead.from_json),
            respelt=data.optional_array("respelt", RespeltClaim.from_json, non_empty=True),
        )


@dataclass(frozen=True)
class ReplayRespelt:
    """Replay reproduces the claims table, and the history held a claim in
    two spellings on the way: a defect of the binaries before semantics
    version 11, not tampering. A rule checked in SQL counted such a claim
    twice, so a decision made while both were held may be wrong. It does
    not pass; `rehearse` names what would be decided otherwise."""

    transitions: int
    claims: int
    respelt: list[RespeltClaim]

    @classmethod
    def from_json(cls, payload: object) -> ReplayRespelt:
        data = _strict(
            "respelt replay", payload, {"status", "transitions", "claims", "respelt"}
        )
        data.constant("status", "respelt")
        return cls(
            transitions=data.integer("transitions"),
            claims=data.integer("claims"),
            respelt=data.array("respelt", RespeltClaim.from_json, non_empty=True),
        )


@dataclass(frozen=True)
class ReplayConflict:
    """A row whose record contradicts the history before it or the
    claims table."""

    transition_id: str
    detail: str

    @classmethod
    def from_json(cls, payload: object) -> ReplayConflict:
        data = _strict("replay conflict", payload, {"transition_id", "detail"})
        return cls(transition_id=data.text("transition_id"), detail=data.text("detail"))


@dataclass(frozen=True)
class ReplayDivergent:
    """The claims table and the audit log disagree, or the log contradicts
    itself - evidence one was edited out of band."""

    only_in_claims_table: list[ClaimInstance]
    only_in_replay: list[ClaimInstance]
    conflicts: list[ReplayConflict]
    respelt: list[RespeltClaim] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> ReplayDivergent:
        data = _strict(
            "divergent replay",
            payload,
            {"status", "only_in_claims_table", "only_in_replay", "conflicts"},
            {"respelt"},
        )
        data.constant("status", "divergent")
        return cls(
            only_in_claims_table=data.array("only_in_claims_table", ClaimInstance.from_json),
            only_in_replay=data.array("only_in_replay", ClaimInstance.from_json),
            conflicts=data.array("conflicts", ReplayConflict.from_json),
            respelt=data.optional_array("respelt", RespeltClaim.from_json, non_empty=True),
        )


ReplayVerdict = ReplayConsistent | ReplayRespelt | ReplayIndeterminate | ReplayDivergent


def parse_verify_outcome(payload: object) -> ReplayVerdict:
    parsers: dict[str, Callable[[object], ReplayVerdict]] = {
        "consistent": ReplayConsistent.from_json,
        "respelt": ReplayRespelt.from_json,
        "indeterminate": ReplayIndeterminate.from_json,
        "divergent": ReplayDivergent.from_json,
    }
    return _by_status(payload, "a replay verdict", parsers)


@dataclass(frozen=True)
class AnchorEvidence:
    """The externally held checkpoint a passing verdict matched, as the
    caller supplied it. ``None`` on a verdict means the report gives no
    anchor evidence; a report from v0.0.21 or earlier never carries it,
    even where an anchor was checked."""

    tree_size: int
    checkpoint_hash: str

    @classmethod
    def from_json(cls, payload: object) -> AnchorEvidence:
        data = _strict("anchor evidence", payload, {"tree_size", "checkpoint_hash"})
        return cls(
            tree_size=data.integer("tree_size"),
            checkpoint_hash=data.text("checkpoint_hash"),
        )


@dataclass(frozen=True)
class TreeIntact:
    checkpoints: int
    tree_size: int
    anchor: AnchorEvidence | None = None

    @classmethod
    def from_json(cls, payload: object) -> TreeIntact:
        data = _strict(
            "intact tree", payload, {"status", "checkpoints", "tree_size"}, {"anchor"}
        )
        data.constant("status", "intact")
        return cls(
            checkpoints=data.integer("checkpoints"),
            tree_size=data.integer("tree_size"),
            anchor=data.optional_nested("anchor", AnchorEvidence.from_json),
        )


@dataclass(frozen=True)
class TreeTampered:
    tree_size: int
    recorded_root: str
    recomputed_root: str

    @classmethod
    def from_json(cls, payload: object) -> TreeTampered:
        data = _strict(
            "tampered tree", payload, {"status", "tree_size", "recorded_root", "recomputed_root"}
        )
        data.constant("status", "tampered")
        return cls(
            tree_size=data.integer("tree_size"),
            recorded_root=data.text("recorded_root"),
            recomputed_root=data.text("recomputed_root"),
        )


@dataclass(frozen=True)
class TreeChainBroken:
    detail: str

    @classmethod
    def from_json(cls, payload: object) -> TreeChainBroken:
        data = _strict("chain-broken tree", payload, {"status", "detail"})
        data.constant("status", "chain_broken")
        return cls(detail=data.text("detail"))


@dataclass(frozen=True)
class TreeAnchorMismatch:
    tree_size: int
    anchor_checkpoint_hash: str
    stored_checkpoint_hash: str | None

    @classmethod
    def from_json(cls, payload: object) -> TreeAnchorMismatch:
        data = _strict(
            "anchor-mismatch tree",
            payload,
            {"status", "tree_size", "anchor_checkpoint_hash", "stored_checkpoint_hash"},
        )
        data.constant("status", "anchor_mismatch")
        return cls(
            tree_size=data.integer("tree_size"),
            anchor_checkpoint_hash=data.text("anchor_checkpoint_hash"),
            stored_checkpoint_hash=data.nullable_text("stored_checkpoint_hash"),
        )


@dataclass(frozen=True)
class TreeMalformedPack:
    """An evidence pack could not be parsed into a checkable tree
    (offline `evidence verify` only)."""

    detail: str

    @classmethod
    def from_json(cls, payload: object) -> TreeMalformedPack:
        data = _strict("malformed pack", payload, {"status", "detail"})
        data.constant("status", "malformed_pack")
        return cls(detail=data.text("detail"))


@dataclass(frozen=True)
class TreeActivationFaulty:
    """The activation's rows are not the shape the migration writes; the
    tree is otherwise intact."""

    detail: str

    @classmethod
    def from_json(cls, payload: object) -> TreeActivationFaulty:
        data = _strict("activation faulty", payload, {"status", "detail"})
        data.constant("status", "activation_faulty")
        return cls(detail=data.text("detail"))


@dataclass(frozen=True)
class TreeUnsupportedPack:
    """An evidence pack of a format this binary does not read: nothing
    about it is established. ``reads`` is the format this binary reads;
    ``written_by`` is what the manifest claims of its writer, unverified."""

    pack_format_version: int
    reads: int
    written_by: str | None
    detail: str

    @classmethod
    def from_json(cls, payload: object) -> TreeUnsupportedPack:
        data = _strict(
            "unsupported pack",
            payload,
            {"status", "pack_format_version", "reads", "written_by", "detail"},
        )
        data.constant("status", "unsupported_pack")
        return cls(
            pack_format_version=data.integer("pack_format_version"),
            reads=data.integer("reads"),
            written_by=data.nullable_text("written_by"),
            detail=data.text("detail"),
        )


@dataclass(frozen=True)
class TreeSignatureInvalid:
    """A checkpoint carries a signature that does not verify over its tree
    head - corruption, or a signed checkpoint altered without re-signing."""

    tree_size: int
    key_id: str
    purpose: str
    public_key: str

    @classmethod
    def from_json(cls, payload: object) -> TreeSignatureInvalid:
        data = _strict(
            "signature-invalid tree",
            payload,
            {"status", "tree_size", "key_id", "purpose", "public_key"},
        )
        data.constant("status", "signature_invalid")
        return cls(
            tree_size=data.integer("tree_size"),
            key_id=data.text("key_id"),
            purpose=data.text("purpose"),
            public_key=data.text("public_key"),
        )


@dataclass(frozen=True)
class TreeUnauthorizedKey:
    """A checkpoint carries a genuine signature, but the signing key was
    not authorised (no admitted `AuditSigningKey` for that exact triple)
    as of the checkpoint's prefix."""

    tree_size: int
    key_id: str
    purpose: str
    public_key: str

    @classmethod
    def from_json(cls, payload: object) -> TreeUnauthorizedKey:
        data = _strict(
            "unauthorized-key tree",
            payload,
            {"status", "tree_size", "key_id", "purpose", "public_key"},
        )
        data.constant("status", "unauthorized_key")
        return cls(
            tree_size=data.integer("tree_size"),
            key_id=data.text("key_id"),
            purpose=data.text("purpose"),
            public_key=data.text("public_key"),
        )


@dataclass(frozen=True)
class TreeSignatureRequired:
    """`--require-signatures` was asked for and this checkpoint is
    unsigned. A compliance-policy verdict, not an intrinsic tamper."""

    tree_size: int

    @classmethod
    def from_json(cls, payload: object) -> TreeSignatureRequired:
        data = _strict("signature-required tree", payload, {"status", "tree_size"})
        data.constant("status", "signature_required")
        return cls(tree_size=data.integer("tree_size"))


@dataclass(frozen=True)
class TreeSigningKeyRequired:
    """`--require-signing-key` pinned a key and this checkpoint carries
    no signature by it. Policy over an otherwise intact tree, whose
    signatures are all genuine and authorised: the pin narrows which
    authorised signer the verifier accepts."""

    tree_size: int
    public_key: str

    @classmethod
    def from_json(cls, payload: object) -> TreeSigningKeyRequired:
        data = _strict("signing-key-required tree", payload, {"status", "tree_size", "public_key"})
        data.constant("status", "signing_key_required")
        return cls(tree_size=data.integer("tree_size"), public_key=data.text("public_key"))


TreeVerification = (
    TreeIntact
    | TreeTampered
    | TreeChainBroken
    | TreeAnchorMismatch
    | TreeMalformedPack
    | TreeActivationFaulty
    | TreeUnsupportedPack
    | TreeSignatureInvalid
    | TreeUnauthorizedKey
    | TreeSignatureRequired
    | TreeSigningKeyRequired
)


def parse_tree_verification(payload: object) -> TreeVerification:
    """The tamper-evidence verdict, the output of `evidence verify` and
    the `tree` half of `verify`."""
    parsers: dict[str, Callable[[object], TreeVerification]] = {
        "intact": TreeIntact.from_json,
        "tampered": TreeTampered.from_json,
        "chain_broken": TreeChainBroken.from_json,
        "anchor_mismatch": TreeAnchorMismatch.from_json,
        "malformed_pack": TreeMalformedPack.from_json,
        "activation_faulty": TreeActivationFaulty.from_json,
        "unsupported_pack": TreeUnsupportedPack.from_json,
        "signature_invalid": TreeSignatureInvalid.from_json,
        "unauthorized_key": TreeUnauthorizedKey.from_json,
        "signature_required": TreeSignatureRequired.from_json,
        "signing_key_required": TreeSigningKeyRequired.from_json,
    }
    return _by_status(payload, "a tree verdict", parsers)


@dataclass(frozen=True)
class ListsExact:
    """Every list of a split predicate has the right row for each claim,
    and no other. `rows` counts them in all lists, not the claims."""

    rows: int

    @classmethod
    def from_json(cls, payload: object) -> ListsExact:
        data = _strict("exact lists", payload, {"status", "rows"})
        data.constant("status", "exact")
        return cls(rows=data.integer("rows", minimum=0))


@dataclass(frozen=True)
class ListDifference:
    """One predicate whose lists differ from its claims: rows the claims
    give and the lists lack, and rows the lists hold beyond them. A row
    that gives a claim the wrong place is both."""

    predicate: str
    missing: int
    extra: int

    @classmethod
    def from_json(cls, payload: object) -> ListDifference:
        data = _strict("list difference", payload, {"predicate", "missing", "extra"})
        return cls(
            predicate=data.text("predicate"),
            missing=data.integer("missing", minimum=0),
            extra=data.integer("extra", minimum=0),
        )


@dataclass(frozen=True)
class ListsDiffer:
    """The stored lists do not match the claims. It does not say why, or
    which earlier decisions were affected."""

    predicates: list[ListDifference]

    @classmethod
    def from_json(cls, payload: object) -> ListsDiffer:
        data = _strict("differing lists", payload, {"status", "predicates"})
        data.constant("status", "differ")
        predicates = data.array("predicates", ListDifference.from_json)
        if not predicates:
            raise EnvelopeError("differing lists: names no predicate")
        return cls(predicates=predicates)


ListsVerification = ListsExact | ListsDiffer


def parse_lists_verification(payload: object) -> ListsVerification:
    """Parse a `lists` verdict by its `status` tag."""
    parsers: dict[str, Callable[[object], ListsVerification]] = {
        "exact": ListsExact.from_json,
        "differ": ListsDiffer.from_json,
    }
    return _by_status(payload, "a lists verdict", parsers)


@dataclass(frozen=True)
class ViewsIntact:
    """Every catalogued view's live definition matches its seal."""

    views_checked: int

    @classmethod
    def from_json(cls, payload: object) -> ViewsIntact:
        data = _strict("intact views", payload, {"status", "views_checked"})
        data.constant("status", "intact")
        return cls(views_checked=data.integer("views_checked", minimum=0))


@dataclass(frozen=True)
class ViewsTampered:
    """The view surface disagrees with its seal: `mismatched` views were
    redefined in place, `missing` views lack a seal row or a live
    definition."""

    mismatched: list[str]
    missing: list[str]

    @classmethod
    def from_json(cls, payload: object) -> ViewsTampered:
        data = _strict("tampered views", payload, {"status", "mismatched", "missing"})
        data.constant("status", "tampered")
        return cls(
            mismatched=data.texts("mismatched"),
            missing=data.texts("missing"),
        )


@dataclass(frozen=True)
class ViewsNotSealed:
    """No seal table in the schema: the views predate sealing or were
    never applied. Visible, not a failure."""

    @classmethod
    def from_json(cls, payload: object) -> ViewsNotSealed:
        data = _strict("unsealed views", payload, {"status"})
        data.constant("status", "not_sealed")
        return cls()


ViewsVerification = ViewsIntact | ViewsTampered | ViewsNotSealed


def parse_views_verification(payload: object) -> ViewsVerification:
    """Parse a `views` verdict by its `status` tag."""
    parsers: dict[str, Callable[[object], ViewsVerification]] = {
        "intact": ViewsIntact.from_json,
        "tampered": ViewsTampered.from_json,
        "not_sealed": ViewsNotSealed.from_json,
    }
    return _by_status(payload, "a views verdict", parsers)


@dataclass(frozen=True)
class WitnessVerdict:
    """One stored external witness, judged: ``verified`` (its token
    chains to a supplied trust anchor), ``untrusted`` (a sound token from
    an authority you did not name), ``unverified`` (sound, no anchors
    supplied), ``unsupported`` (this verifier cannot check it), or
    ``invalid`` (it does not vouch for this checkpoint - the one standing
    that fails the command). ``attested_at`` is the authority's time,
    present whenever the token could be read. ``no_later_than`` is the
    latest time the token supports, ``attested_at`` plus the accuracy it
    states, and the one to compare with a deadline; absent when the token
    states no accuracy."""

    scheme: str
    submitted_to: str
    status: str
    attested_at: datetime | None = None
    detail: str | None = None
    no_later_than: datetime | None = None

    @classmethod
    def from_json(cls, payload: object) -> WitnessVerdict:
        data = _strict(
            "witness verdict",
            payload,
            {"scheme", "submitted_to", "status"},
            optional={"attested_at", "no_later_than", "detail"},
        )
        return cls(
            scheme=data.member("scheme", {"rfc3161"}),
            submitted_to=data.text("submitted_to"),
            status=data.member(
                "status", {"verified", "untrusted", "unverified", "unsupported", "invalid"}
            ),
            attested_at=data.optional_timestamp("attested_at"),
            detail=data.optional_text("detail"),
            no_later_than=data.optional_timestamp("no_later_than"),
        )


@dataclass(frozen=True)
class CheckpointWitnesses:
    """A checkpoint's witnesses, judged."""

    tree_size: int
    witnesses: list[WitnessVerdict]

    @classmethod
    def from_json(cls, payload: object) -> CheckpointWitnesses:
        data = _strict("checkpoint witnesses", payload, {"tree_size", "witnesses"})
        return cls(
            tree_size=data.integer("tree_size"),
            witnesses=data.array("witnesses", WitnessVerdict.from_json),
        )


@dataclass(frozen=True)
class WitnessesReport:
    """What the external witnesses on a chain of checkpoints prove.
    ``earliest_attested_at`` is the earliest time any VERIFIED witness
    states; absent when none verified."""

    checkpoints: list[CheckpointWitnesses]
    earliest_attested_at: datetime | None = None

    @classmethod
    def from_json(cls, payload: object) -> WitnessesReport:
        data = _strict(
            "witnesses report", payload, {"checkpoints"}, optional={"earliest_attested_at"}
        )
        return cls(
            checkpoints=data.array("checkpoints", CheckpointWitnesses.from_json),
            earliest_attested_at=data.optional_timestamp("earliest_attested_at"),
        )


@dataclass(frozen=True)
class AuditHead:
    """The committed log as a checkpoint taken now would see it:
    ``tree_size`` is the stable prefix it would cover, and
    ``beyond_prefix`` the committed rows beyond the watermark observed
    during this read. They may be waiting for an earlier writer to finish,
    or may have committed since the watermark was read."""

    tree_size: int
    beyond_prefix: int

    @classmethod
    def from_json(cls, payload: object) -> AuditHead:
        data = _strict("audit head", payload, {"tree_size", "beyond_prefix"})
        return cls(
            tree_size=data.integer("tree_size", minimum=0),
            beyond_prefix=data.integer("beyond_prefix", minimum=0),
        )


@dataclass(frozen=True)
class CheckpointsRead:
    """`inspect checkpoints`: the head, every checkpoint as stored, and
    their witnesses judged as ``audit verify`` judges them (``None`` when
    no checkpoint has one). A verified witness says the checkpoint existed
    by its time, not that the log still agrees with it; nothing here is
    proved, the tree and the signatures included."""

    head: AuditHead
    checkpoints: list[Checkpoint]
    witnesses: WitnessesReport | None = None

    @classmethod
    def from_json(cls, payload: object) -> CheckpointsRead:
        data = _strict(
            "checkpoints read", payload, {"head", "checkpoints"}, optional={"witnesses"}
        )
        return cls(
            head=data.nested("head", AuditHead.from_json),
            checkpoints=data.array("checkpoints", Checkpoint.from_json),
            witnesses=data.optional_nested("witnesses", WitnessesReport.from_json),
        )


@dataclass(frozen=True)
class RoleRebinding:
    """A login-role name seen under a new OID: the role was dropped and
    created again. The transitions are the last and first observed in the
    rows compared, not necessarily the last and first in the log."""

    role: str
    previous_oid: int
    last_observed_transition: str
    new_oid: int
    first_observed_transition: str

    @classmethod
    def from_json(cls, payload: object) -> RoleRebinding:
        data = _strict(
            "role rebinding",
            payload,
            {"role", "previous_oid", "last_observed_transition", "new_oid",
             "first_observed_transition"},
        )
        return cls(
            role=data.text("role"),
            previous_oid=data.integer("previous_oid", minimum=0),
            last_observed_transition=data.text("last_observed_transition"),
            new_oid=data.integer("new_oid", minimum=0),
            first_observed_transition=data.text("first_observed_transition"),
        )


@dataclass(frozen=True)
class RoleRebindingsEvaluated:
    """Role rebindings compared over rows an intact verdict established.
    ``scope`` is ``complete_prefix``, ``window`` or ``selective``; rows
    without an OID could not show a change. A change is a finding, never a
    failure."""

    scope: str
    rows_with_oid: int
    rows_without_oid: int
    changes: list[RoleRebinding]

    @classmethod
    def from_json(cls, payload: object) -> RoleRebindingsEvaluated:
        data = _strict(
            "role rebindings",
            payload,
            {"status", "scope", "rows_with_oid", "rows_without_oid", "changes"},
        )
        data.constant("status", "evaluated")
        return cls(
            scope=data.member("scope", {"complete_prefix", "window", "selective"}),
            rows_with_oid=data.integer("rows_with_oid", minimum=0),
            rows_without_oid=data.integer("rows_without_oid", minimum=0),
            changes=data.array("changes", RoleRebinding.from_json),
        )


@dataclass(frozen=True)
class RoleRebindingsNotEvaluated:
    """The verdict did not establish the rows, so nothing is reported
    from them."""

    @classmethod
    def from_json(cls, payload: object) -> RoleRebindingsNotEvaluated:
        data = _strict("role rebindings", payload, {"status"})
        data.constant("status", "not_evaluated")
        return cls()


RoleRebindings = RoleRebindingsEvaluated | RoleRebindingsNotEvaluated


def parse_role_rebindings(payload: object) -> RoleRebindings:
    """Parse the role-rebinding finding by its `status` tag."""
    parsers: dict[str, Callable[[object], RoleRebindings]] = {
        "evaluated": RoleRebindingsEvaluated.from_json,
        "not_evaluated": RoleRebindingsNotEvaluated.from_json,
    }
    return _by_status(payload, "a role-rebinding finding", parsers)


@dataclass(frozen=True)
class VerifyReport:
    """The `verify` envelope: the replay verdict beside the
    tamper-evidence verdict, the login roles seen under a new OID in the
    rows the tree covered, plus the verdict on the lists of split
    predicates when there are any, plus the generated-view-surface verdict when
    the verifier asked for it (`--views-schema`), plus what the
    checkpoints' external witnesses prove when any carries one.

    `passes` is whether the verification passed under the checks it was
    asked for, decided as the binary's exit code is: replay consistent, tree
    intact, no list that differs, a checked view surface not tampered (`not_sealed` passes), and
    no witness judged invalid. Read it rather than re-deriving the rule."""

    passes: bool
    replay: ReplayVerdict
    tree: TreeVerification
    role_rebindings: RoleRebindings
    lists: ListsVerification | None = None
    views: ViewsVerification | None = None
    witnesses: WitnessesReport | None = None

    @classmethod
    def from_json(cls, payload: object) -> VerifyReport:
        data = _strict(
            "verify report",
            payload,
            {"passes", "replay", "tree", "role_rebindings"},
            optional={"lists", "views", "witnesses"},
        )
        return cls(
            passes=data.flag("passes"),
            replay=data.nested("replay", parse_verify_outcome),
            tree=data.nested("tree", parse_tree_verification),
            role_rebindings=data.nested("role_rebindings", parse_role_rebindings),
            lists=data.optional_nested("lists", parse_lists_verification),
            views=data.optional_nested("views", parse_views_verification),
            witnesses=data.optional_nested("witnesses", WitnessesReport.from_json),
        )


@dataclass(frozen=True)
class TreeHeadSignature:
    """One Ed25519 attestation over a tree head: who signed it (`key_id`
    + `public_key`), what the key is authorised for (`purpose`), and the
    signature - the latter two rendered `ed25519-pub:`/`ed25519-sig:`."""

    key_id: str
    purpose: str
    public_key: str
    signature: str

    @classmethod
    def from_json(cls, payload: object) -> TreeHeadSignature:
        data = _strict(
            "tree-head signature", payload, {"key_id", "purpose", "public_key", "signature"}
        )
        return cls(
            key_id=data.text("key_id"),
            purpose=data.text("purpose"),
            public_key=data.text("public_key"),
            signature=data.text("signature"),
        )


@dataclass(frozen=True)
class Witness:
    """One external witness to a tree head: the authority's exact
    response (`proof`, base64) and where it was obtained. The attested
    time and whether it verifies are read from the proof by the
    verifier, never stored."""

    scheme: str
    proof: str
    submitted_to: str

    @classmethod
    def from_json(cls, payload: object) -> Witness:
        data = _strict("witness", payload, {"scheme", "proof", "submitted_to"})
        return cls(
            scheme=data.member("scheme", {"rfc3161"}),
            proof=data.text("proof"),
            submitted_to=data.text("submitted_to"),
        )


@dataclass(frozen=True)
class Checkpoint:
    """A signed-tree-head commitment to a prefix of the audit log; held
    externally, it is the anchor `verify`/`evidence verify` check
    against. `signatures` is empty (and omitted from JSON) when the
    checkpoint is unsigned."""

    tree_size: int
    root_hash: str
    prev_checkpoint_hash: str | None
    checkpoint_hash: str
    signatures: list[TreeHeadSignature] = field(default_factory=list)
    witnesses: list[Witness] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> Checkpoint:
        data = _strict(
            "checkpoint",
            payload,
            {"tree_size", "root_hash", "prev_checkpoint_hash", "checkpoint_hash"},
            {"signatures", "witnesses"},
        )
        return _checkpoint(data)


def _checkpoint(data: _Fields) -> Checkpoint:
    return Checkpoint(
        tree_size=data.integer("tree_size"),
        root_hash=data.text("root_hash"),
        prev_checkpoint_hash=data.nullable_text("prev_checkpoint_hash"),
        checkpoint_hash=data.text("checkpoint_hash"),
        signatures=data.optional_array("signatures", TreeHeadSignature.from_json),
        witnesses=data.optional_array("witnesses", Witness.from_json),
    )


def _checkpoint_from_flattened(name: str, status: str, payload: object) -> Checkpoint:
    # The `checkpoint` command flattens the checkpoint fields beside a
    # `status` tag, so the bare-checkpoint parser (which forbids
    # `status`) cannot read it directly.
    data = _strict(
        name,
        payload,
        {"status", "tree_size", "root_hash", "prev_checkpoint_hash", "checkpoint_hash"},
        {"signatures", "witnesses"},
    )
    data.constant("status", status)
    return _checkpoint(data)


@dataclass(frozen=True)
class CheckpointCreated:
    checkpoint: Checkpoint

    @classmethod
    def from_json(cls, payload: object) -> CheckpointCreated:
        return cls(checkpoint=_checkpoint_from_flattened("created checkpoint", "created", payload))


@dataclass(frozen=True)
class CheckpointNoNewRows:
    """The stable prefix had not grown; the current head, returned
    unchanged - still a usable anchor."""

    checkpoint: Checkpoint

    @classmethod
    def from_json(cls, payload: object) -> CheckpointNoNewRows:
        return cls(checkpoint=_checkpoint_from_flattened("no-new-rows checkpoint", "no_new_rows", payload))


def parse_checkpoint_outcome(payload: object) -> CheckpointCreated | CheckpointNoNewRows:
    parsers: dict[str, Callable[[object], CheckpointCreated | CheckpointNoNewRows]] = {
        "created": CheckpointCreated.from_json,
        "no_new_rows": CheckpointNoNewRows.from_json,
    }
    return _by_status(payload, "a checkpoint outcome", parsers)


@dataclass(frozen=True)
class CheckpointRefusal:
    """The refusal of ``audit checkpoint`` with ``covering``: the
    transition is committed but outside the stable prefix that run could
    checkpoint. Nothing was recorded."""

    code: str
    error: str
    transition_id: str
    tree_size: int

    @classmethod
    def from_json(cls, payload: object) -> CheckpointRefusal:
        data = _strict(
            "checkpoint refusal",
            payload,
            {"code", "error", "status", "transition_id", "tree_size"},
        )
        data.constant("status", "error")
        data.constant("code", "transition_not_covered")
        return cls(
            code="transition_not_covered",
            error=data.text("error"),
            transition_id=data.text("transition_id"),
            tree_size=data.integer("tree_size", minimum=0),
        )


#: Why ``check``, ``migrate`` or ``provision_indexes`` produced no report.
PREFLIGHT_CODES = frozenset(
    {
        "connect_failed",
        "not_initialised",
        "schema_below_baseline",
        "schema_ahead",
        "schema_behind",
        "schema_record_altered",
    }
)


@dataclass(frozen=True)
class PreflightError:
    """What ``check`` with a database, ``migrate`` or ``provision_indexes``
    met before its first query of the deployment, in place of its report.
    Nothing durable happened. The client raises it as a
    ``MorphologRequestError`` carrying the code."""

    code: str
    error: str

    @classmethod
    def from_json(cls, payload: object) -> PreflightError:
        data = _strict("preflight error", payload, {"code", "error", "status"})
        data.constant("status", "error")
        return cls(code=data.member("code", PREFLIGHT_CODES), error=data.text("error"))


@dataclass(frozen=True)
class PrefixPackManifest:
    """Line 1 of a complete-prefix evidence pack. The next
    ``checkpoint_count`` lines are checkpoints, then exactly ``tree_size``
    audit rows in log order."""

    pack_format_version: int
    pack_kind: str
    morpholog_version: str
    tree_size: int
    root_hash: str
    checkpoint_hash: str
    checkpoint_count: int

    @classmethod
    def from_json(cls, payload: object) -> PrefixPackManifest:
        data = _strict(
            "prefix pack manifest",
            payload,
            {
                "pack_format_version",
                "pack_kind",
                "morpholog_version",
                "tree_size",
                "root_hash",
                "checkpoint_hash",
                "checkpoint_count",
            },
        )
        return cls(
            pack_format_version=data.integer("pack_format_version"),
            pack_kind=data.text("pack_kind"),
            morpholog_version=data.text("morpholog_version"),
            tree_size=data.integer("tree_size"),
            root_hash=data.text("root_hash"),
            checkpoint_hash=data.text("checkpoint_hash"),
            checkpoint_count=data.integer("checkpoint_count", minimum=0),
        )


@dataclass(frozen=True)
class WindowPackManifest:
    pack_format_version: int
    pack_kind: str
    morpholog_version: str
    from_tree_size: int
    to_tree_size: int
    from_checkpoint_hash: str
    to_checkpoint_hash: str
    from_root_hash: str
    to_root_hash: str

    @classmethod
    def from_json(cls, payload: object) -> WindowPackManifest:
        data = _strict(
            "window pack manifest",
            payload,
            {
                "pack_format_version",
                "pack_kind",
                "morpholog_version",
                "from_tree_size",
                "to_tree_size",
                "from_checkpoint_hash",
                "to_checkpoint_hash",
                "from_root_hash",
                "to_root_hash",
            },
        )
        return cls(
            pack_format_version=data.integer("pack_format_version"),
            pack_kind=data.text("pack_kind"),
            morpholog_version=data.text("morpholog_version"),
            from_tree_size=data.integer("from_tree_size"),
            to_tree_size=data.integer("to_tree_size"),
            from_checkpoint_hash=data.text("from_checkpoint_hash"),
            to_checkpoint_hash=data.text("to_checkpoint_hash"),
            from_root_hash=data.text("from_root_hash"),
            to_root_hash=data.text("to_root_hash"),
        )


@dataclass(frozen=True)
class RowInclusionProof:
    """One window row's inclusion proof: the row sits at ``leaf_index`` in
    the to-checkpoint's tree, proven by ``proof`` (sibling hashes)."""

    leaf_index: int
    proof: list[str]

    @classmethod
    def from_json(cls, payload: object) -> RowInclusionProof:
        data = _strict("row inclusion proof", payload, {"leaf_index", "proof"})
        return cls(leaf_index=data.integer("leaf_index"), proof=data.texts("proof"))


@dataclass(frozen=True)
class WindowEvidencePack:
    """A windowed evidence pack: the interval [from, to) of the audit log,
    proven a faithful append-only continuation of an earlier checkpoint by
    a consistency proof plus one inclusion proof per row."""

    manifest: WindowPackManifest
    from_checkpoint: Checkpoint
    to_checkpoint: Checkpoint
    consistency_proof: list[str]
    rows: list[AuditRow]
    inclusion_proofs: list[RowInclusionProof]

    @classmethod
    def from_json(cls, payload: object) -> WindowEvidencePack:
        data = _strict(
            "window evidence pack",
            payload,
            {
                "manifest",
                "from_checkpoint",
                "to_checkpoint",
                "consistency_proof",
                "rows",
                "inclusion_proofs",
            },
        )
        return cls(
            manifest=data.nested("manifest", WindowPackManifest.from_json),
            from_checkpoint=data.nested("from_checkpoint", Checkpoint.from_json),
            to_checkpoint=data.nested("to_checkpoint", Checkpoint.from_json),
            consistency_proof=data.texts("consistency_proof"),
            rows=data.array("rows", AuditRow.from_json),
            inclusion_proofs=data.array("inclusion_proofs", RowInclusionProof.from_json),
        )


@dataclass(frozen=True)
class WindowIntact:
    from_tree_size: int
    to_tree_size: int
    rows: int
    anchor: AnchorEvidence | None = None

    @classmethod
    def from_json(cls, payload: object) -> WindowIntact:
        data = _strict(
            "intact window",
            payload,
            {"status", "from_tree_size", "to_tree_size", "rows"},
            {"anchor"},
        )
        data.constant("status", "intact")
        return cls(
            from_tree_size=data.integer("from_tree_size"),
            to_tree_size=data.integer("to_tree_size"),
            rows=data.integer("rows"),
            anchor=data.optional_nested("anchor", AnchorEvidence.from_json),
        )


@dataclass(frozen=True)
class WindowInconsistentExtension:
    """The later checkpoint is not an append-only extension of the earlier
    one - the prior period was altered."""

    from_tree_size: int
    to_tree_size: int

    @classmethod
    def from_json(cls, payload: object) -> WindowInconsistentExtension:
        data = _strict(
            "inconsistent-extension window", payload, {"status", "from_tree_size", "to_tree_size"}
        )
        data.constant("status", "inconsistent_extension")
        return cls(from_tree_size=data.integer("from_tree_size"), to_tree_size=data.integer("to_tree_size"))


@dataclass(frozen=True)
class WindowRowNotIncluded:
    """A window row is not included at its declared position in the later
    checkpoint - the exported rows are not the genuine suffix."""

    leaf_index: int

    @classmethod
    def from_json(cls, payload: object) -> WindowRowNotIncluded:
        data = _strict("row-not-included window", payload, {"status", "leaf_index"})
        data.constant("status", "row_not_included")
        return cls(leaf_index=data.integer("leaf_index"))


@dataclass(frozen=True)
class WindowAnchorMismatch:
    """An externally held anchor disagrees with the pack's from-checkpoint."""

    tree_size: int
    anchor_checkpoint_hash: str
    pack_checkpoint_hash: str

    @classmethod
    def from_json(cls, payload: object) -> WindowAnchorMismatch:
        data = _strict(
            "anchor-mismatch window",
            payload,
            {"status", "tree_size", "anchor_checkpoint_hash", "pack_checkpoint_hash"},
        )
        data.constant("status", "anchor_mismatch")
        return cls(
            tree_size=data.integer("tree_size"),
            anchor_checkpoint_hash=data.text("anchor_checkpoint_hash"),
            pack_checkpoint_hash=data.text("pack_checkpoint_hash"),
        )


@dataclass(frozen=True)
class WindowSignatureInvalid:
    """The to-checkpoint carries a signature that does not verify over its
    tree head (cryptographic check only; authority is not judged here)."""

    tree_size: int
    key_id: str
    purpose: str
    public_key: str

    @classmethod
    def from_json(cls, payload: object) -> WindowSignatureInvalid:
        data = _strict(
            "signature-invalid window",
            payload,
            {"status", "tree_size", "key_id", "purpose", "public_key"},
        )
        data.constant("status", "signature_invalid")
        return cls(
            tree_size=data.integer("tree_size"),
            key_id=data.text("key_id"),
            purpose=data.text("purpose"),
            public_key=data.text("public_key"),
        )


@dataclass(frozen=True)
class WindowSignatureRequired:
    """``--require-signatures`` was asked for and the to-checkpoint is
    unsigned. A compliance-policy verdict, not an intrinsic tamper."""

    tree_size: int

    @classmethod
    def from_json(cls, payload: object) -> WindowSignatureRequired:
        data = _strict("signature-required window", payload, {"status", "tree_size"})
        data.constant("status", "signature_required")
        return cls(tree_size=data.integer("tree_size"))


@dataclass(frozen=True)
class WindowMalformed:
    """The window pack is not a well-formed v2 artefact - it never had a
    chance to prove anything."""

    detail: str

    @classmethod
    def from_json(cls, payload: object) -> WindowMalformed:
        data = _strict("malformed window", payload, {"status", "detail"})
        data.constant("status", "malformed")
        return cls(detail=data.text("detail"))


WindowVerification = (
    WindowIntact
    | WindowInconsistentExtension
    | WindowRowNotIncluded
    | WindowAnchorMismatch
    | WindowSignatureInvalid
    | WindowSignatureRequired
    | WindowMalformed
)


def parse_window_verification(payload: object) -> WindowVerification:
    """The windowed-pack verdict, the output of ``evidence verify`` on a v2
    window pack."""
    parsers: dict[str, Callable[[object], WindowVerification]] = {
        "intact": WindowIntact.from_json,
        "inconsistent_extension": WindowInconsistentExtension.from_json,
        "row_not_included": WindowRowNotIncluded.from_json,
        "anchor_mismatch": WindowAnchorMismatch.from_json,
        "signature_invalid": WindowSignatureInvalid.from_json,
        "signature_required": WindowSignatureRequired.from_json,
        "malformed": WindowMalformed.from_json,
    }
    return _by_status(payload, "a window verdict", parsers)


@dataclass(frozen=True)
class SelectivePackManifest:
    """The selective pack's header: the covering checkpoint's coordinates."""

    pack_format_version: int
    pack_kind: str
    morpholog_version: str
    tree_size: int
    root_hash: str
    checkpoint_hash: str

    @classmethod
    def from_json(cls, payload: object) -> SelectivePackManifest:
        data = _strict(
            "selective pack manifest",
            payload,
            {"pack_format_version", "pack_kind", "morpholog_version", "tree_size", "root_hash", "checkpoint_hash"},
        )
        return cls(
            pack_format_version=data.integer("pack_format_version"),
            pack_kind=data.text("pack_kind"),
            morpholog_version=data.text("morpholog_version"),
            tree_size=data.integer("tree_size"),
            root_hash=data.text("root_hash"),
            checkpoint_hash=data.text("checkpoint_hash"),
        )


@dataclass(frozen=True)
class SelectiveEvidencePack:
    """A selective evidence pack: a CHOSEN subset of audit rows, each proven
    included at its declared position under the covering checkpoint.
    Undisclosed rows are absent entirely. It proves the disclosed rows
    authentic - never that the selection is complete."""

    manifest: SelectivePackManifest
    checkpoint: Checkpoint
    rows: list[AuditRow]
    inclusion_proofs: list[RowInclusionProof]

    @classmethod
    def from_json(cls, payload: object) -> SelectiveEvidencePack:
        data = _strict(
            "selective evidence pack",
            payload,
            {"manifest", "checkpoint", "rows", "inclusion_proofs"},
        )
        return cls(
            manifest=data.nested("manifest", SelectivePackManifest.from_json),
            checkpoint=data.nested("checkpoint", Checkpoint.from_json),
            rows=data.array("rows", AuditRow.from_json),
            inclusion_proofs=data.array("inclusion_proofs", RowInclusionProof.from_json),
        )


@dataclass(frozen=True)
class SelectiveIntact:
    """Every disclosed row is included at its declared position.
    ``rows_disclosed`` counts what the pack chose to show - it says nothing
    about how many rows the tree holds or the selection missed."""

    tree_size: int
    rows_disclosed: int
    anchor: AnchorEvidence | None = None

    @classmethod
    def from_json(cls, payload: object) -> SelectiveIntact:
        data = _strict(
            "intact selective", payload, {"status", "tree_size", "rows_disclosed"}, {"anchor"}
        )
        data.constant("status", "intact")
        return cls(
            tree_size=data.integer("tree_size"),
            rows_disclosed=data.integer("rows_disclosed", minimum=1),
            anchor=data.optional_nested("anchor", AnchorEvidence.from_json),
        )


@dataclass(frozen=True)
class SelectiveRowNotIncluded:
    """A disclosed row is not the row the checkpoint committed to at its
    declared position."""

    leaf_index: int

    @classmethod
    def from_json(cls, payload: object) -> SelectiveRowNotIncluded:
        data = _strict("row-not-included selective", payload, {"status", "leaf_index"})
        data.constant("status", "row_not_included")
        return cls(leaf_index=data.integer("leaf_index"))


@dataclass(frozen=True)
class SelectiveAnchorMismatch:
    """An externally held anchor disagrees with the pack's checkpoint."""

    tree_size: int
    anchor_checkpoint_hash: str
    pack_checkpoint_hash: str

    @classmethod
    def from_json(cls, payload: object) -> SelectiveAnchorMismatch:
        data = _strict(
            "anchor-mismatch selective",
            payload,
            {"status", "tree_size", "anchor_checkpoint_hash", "pack_checkpoint_hash"},
        )
        data.constant("status", "anchor_mismatch")
        return cls(
            tree_size=data.integer("tree_size"),
            anchor_checkpoint_hash=data.text("anchor_checkpoint_hash"),
            pack_checkpoint_hash=data.text("pack_checkpoint_hash"),
        )


@dataclass(frozen=True)
class SelectiveSignatureInvalid:
    """The checkpoint carries a signature that does not verify over its
    tree head (cryptographic check only; authority is not judged here)."""

    tree_size: int
    key_id: str
    purpose: str
    public_key: str

    @classmethod
    def from_json(cls, payload: object) -> SelectiveSignatureInvalid:
        data = _strict(
            "signature-invalid selective",
            payload,
            {"status", "tree_size", "key_id", "purpose", "public_key"},
        )
        data.constant("status", "signature_invalid")
        return cls(
            tree_size=data.integer("tree_size"),
            key_id=data.text("key_id"),
            purpose=data.text("purpose"),
            public_key=data.text("public_key"),
        )


@dataclass(frozen=True)
class SelectiveSignatureRequired:
    """``--require-signatures`` was asked for and the covering checkpoint
    carries no signature."""

    tree_size: int

    @classmethod
    def from_json(cls, payload: object) -> SelectiveSignatureRequired:
        data = _strict("signature-required selective", payload, {"status", "tree_size"})
        data.constant("status", "signature_required")
        return cls(tree_size=data.integer("tree_size"))


@dataclass(frozen=True)
class SelectiveMalformed:
    """The selective pack is not a well-formed v3 artefact - it never had a
    chance to prove anything."""

    detail: str

    @classmethod
    def from_json(cls, payload: object) -> SelectiveMalformed:
        data = _strict("malformed selective", payload, {"status", "detail"})
        data.constant("status", "malformed")
        return cls(detail=data.text("detail"))


SelectiveVerification = (
    SelectiveIntact
    | SelectiveRowNotIncluded
    | SelectiveAnchorMismatch
    | SelectiveSignatureInvalid
    | SelectiveSignatureRequired
    | SelectiveMalformed
)


def parse_selective_verification(payload: object) -> SelectiveVerification:
    """The selective-pack verdict, the output of ``evidence verify`` on a v3
    selective pack."""
    parsers: dict[str, Callable[[object], SelectiveVerification]] = {
        "intact": SelectiveIntact.from_json,
        "row_not_included": SelectiveRowNotIncluded.from_json,
        "anchor_mismatch": SelectiveAnchorMismatch.from_json,
        "signature_invalid": SelectiveSignatureInvalid.from_json,
        "signature_required": SelectiveSignatureRequired.from_json,
        "malformed": SelectiveMalformed.from_json,
    }
    return _by_status(payload, "a selective verdict", parsers)


_PackVerdict = TypeVar("_PackVerdict")


@dataclass(frozen=True)
class PackVerificationReport(Generic[_PackVerdict]):
    """The `verify-pack` envelope: the pack's own verdict, the login roles
    seen under a new OID among its rows, and, when asked for, what its
    checkpoints' witnesses prove. ``witnesses`` is absent unless requested,
    or when no checkpoint in the pack carries one.

    ``passes`` is whether the verification passed under the checks it was
    asked for, decided as the binary's exit code is: an intact verdict and
    no witness judged ``invalid``. ``verified``, ``untrusted``,
    ``unverified`` and ``unsupported`` do not fail it, and witnesses not
    asked for were not judged. Read it rather than re-deriving the rule."""

    passes: bool
    verdict: _PackVerdict
    role_rebindings: RoleRebindings
    witnesses: WitnessesReport | None = None

    @classmethod
    def from_json(
        cls, payload: object, parse_verdict: Callable[[object], _PackVerdict]
    ) -> PackVerificationReport[_PackVerdict]:
        data = _strict(
            "pack verification report",
            payload,
            {"passes", "verdict", "role_rebindings"},
            optional={"witnesses"},
        )
        return cls(
            passes=data.flag("passes"),
            verdict=data.nested("verdict", parse_verdict),
            role_rebindings=data.nested("role_rebindings", parse_role_rebindings),
            witnesses=data.optional_nested("witnesses", WitnessesReport.from_json),
        )


@dataclass(frozen=True)
class ReceiptCheckpoint:
    """The history a receipt names: what a checkpoint commits to.
    Signatures and witnesses are outside it."""

    tree_size: int
    root_hash: str
    checkpoint_hash: str

    @classmethod
    def from_json(cls, payload: object) -> ReceiptCheckpoint:
        data = _strict(
            "receipt checkpoint", payload, {"tree_size", "root_hash", "checkpoint_hash"}
        )
        return cls(
            tree_size=data.integer("tree_size", minimum=0),
            root_hash=data.text("root_hash"),
            checkpoint_hash=data.text("checkpoint_hash"),
        )


@dataclass(frozen=True)
class ReceiptQuery:
    """The question a receipt answers: every row of a derived claim."""

    kind: str
    predicate: str

    @classmethod
    def from_json(cls, payload: object) -> ReceiptQuery:
        data = _strict("receipt query", payload, {"kind", "predicate"})
        data.constant("kind", "derived")
        return cls(kind="derived", predicate=data.text("predicate"))


@dataclass(frozen=True)
class EvaluationReceipt:
    """The `audit receipt` envelope: under the programme `program_hash`
    names and semantics `semantics_version`, over the history `checkpoint`
    commits to, `query` gives `answer`. `audit_verify_receipt` recomputes
    it; the answer is never trusted for being stated."""

    receipt_format_version: int
    program_hash: str
    semantics_version: int
    checkpoint: ReceiptCheckpoint
    query: ReceiptQuery
    answer: list[ClaimInstance]

    @classmethod
    def from_json(cls, payload: object) -> EvaluationReceipt:
        data = _strict(
            "evaluation receipt",
            payload,
            {
                "receipt_format_version",
                "program_hash",
                "semantics_version",
                "checkpoint",
                "query",
                "answer",
            },
        )
        return cls(
            receipt_format_version=data.integer("receipt_format_version", minimum=1),
            program_hash=data.text("program_hash"),
            semantics_version=data.integer("semantics_version", minimum=1),
            checkpoint=data.nested("checkpoint", ReceiptCheckpoint.from_json),
            query=data.nested("query", ReceiptQuery.from_json),
            answer=data.array("answer", ClaimInstance.from_json),
        )


def _status_only(label: str, status: str) -> Callable[[object], str]:
    """A variant that carries nothing but its status, read as that
    status."""

    def parse(payload: object) -> str:
        _strict(label, payload, {"status"}).constant("status", status)
        return status

    return parse


@dataclass(frozen=True)
class ReceiptMalformed:
    """The receipt does not parse, or is not in its one canonical form."""

    detail: str

    @classmethod
    def from_json(cls, payload: object) -> ReceiptMalformed:
        data = _strict("malformed receipt", payload, {"status", "detail"})
        data.constant("status", "malformed")
        return cls(detail=data.text("detail"))


@dataclass(frozen=True)
class CheckpointDiffers:
    """The pack covers another history than the receipt names."""

    receipt: ReceiptCheckpoint
    pack: ReceiptCheckpoint

    @classmethod
    def from_json(cls, payload: object) -> CheckpointDiffers:
        data = _strict("differing checkpoint", payload, {"status", "receipt", "pack"})
        data.constant("status", "differs")
        return cls(
            receipt=data.nested("receipt", ReceiptCheckpoint.from_json),
            pack=data.nested("pack", ReceiptCheckpoint.from_json),
        )


@dataclass(frozen=True)
class ProgramDiffers:
    """The supplied programme means something other than the receipt
    names; comments, formatting and surface spelling never cause this."""

    receipt: str
    supplied: str

    @classmethod
    def from_json(cls, payload: object) -> ProgramDiffers:
        data = _strict("differing programme", payload, {"status", "receipt", "supplied"})
        data.constant("status", "differs")
        return cls(receipt=data.text("receipt"), supplied=data.text("supplied"))


@dataclass(frozen=True)
class AnswerDiffers:
    """Rows the recomputation gives that the receipt lacks (`missing`),
    and rows the receipt states that it does not give (`unexpected`)."""

    missing: int
    unexpected: int

    @classmethod
    def from_json(cls, payload: object) -> AnswerDiffers:
        data = _strict("differing answer", payload, {"status", "missing", "unexpected"})
        data.constant("status", "differs")
        return cls(
            missing=data.integer("missing", minimum=0),
            unexpected=data.integer("unexpected", minimum=0),
        )


@dataclass(frozen=True)
class QueryUnknown:
    """The programme derives no such predicate: not an empty answer."""

    predicate: str

    @classmethod
    def from_json(cls, payload: object) -> QueryUnknown:
        data = _strict("unknown query", payload, {"status", "predicate"})
        data.constant("status", "query_unknown")
        return cls(predicate=data.text("predicate"))


@dataclass(frozen=True)
class EvaluationErrored:
    """Recomputing the answer raised an evaluation error."""

    detail: str

    @classmethod
    def from_json(cls, payload: object) -> EvaluationErrored:
        data = _strict("errored evaluation", payload, {"status", "detail"})
        data.constant("status", "errored")
        return cls(detail=data.text("detail"))


@dataclass(frozen=True)
class NotReEvaluated:
    """Every other layer holds, but the receipt was computed under
    semantics this binary does not implement."""

    receipt_semantics: int
    binary_semantics: int

    @classmethod
    def from_json(cls, payload: object) -> NotReEvaluated:
        data = _strict(
            "evaluation not re-run",
            payload,
            {"status", "receipt_semantics", "binary_semantics"},
        )
        data.constant("status", "not_re_evaluated")
        return cls(
            receipt_semantics=data.integer("receipt_semantics", minimum=0),
            binary_semantics=data.integer("binary_semantics", minimum=0),
        )


_PACK_VERDICT_PARSERS: dict[
    str, Callable[[object], TreeVerification | WindowVerification | SelectiveVerification]
] = {
    "prefix": lambda v: parse_tree_verification(v),
    "window": lambda v: parse_window_verification(v),
    "selective": lambda v: parse_selective_verification(v),
}


@dataclass(frozen=True)
class ReceiptVerificationReport:
    """The `audit verify-receipt` envelope, one layer per field. A layer
    that carries nothing but its status reads as that status (`complete`,
    `matches`, `reproduced`, `not_checked`, `not_evaluated`...).
    `evidence` is the pack's own report, with a verdict of the kind
    `verdict_kind` names. Evaluation runs only when the evidence is an
    intact complete prefix and the checkpoint and programme match; a
    witness judged invalid in `evidence` fails the receipt without
    stopping it, so `evaluation == "reproduced"` alone is not a pass.
    `passes` is the binary's verdict over every layer, decided as its exit
    code is: read it rather than re-deriving the rule."""

    passes: bool
    receipt: str | ReceiptMalformed
    verdict_kind: str
    evidence: PackVerificationReport[TreeVerification | WindowVerification | SelectiveVerification]
    completeness: str
    checkpoint: str | CheckpointDiffers
    program: str | ProgramDiffers
    evaluation: str | AnswerDiffers | QueryUnknown | EvaluationErrored | NotReEvaluated

    @classmethod
    def from_json(cls, payload: object) -> ReceiptVerificationReport:
        data = _strict(
            "receipt verification report",
            payload,
            {
                "passes",
                "receipt",
                "verdict_kind",
                "evidence",
                "completeness",
                "checkpoint",
                "program",
                "evaluation",
            },
        )
        verdict_kind = data.member("verdict_kind", set(_PACK_VERDICT_PARSERS))
        parse_verdict = _PACK_VERDICT_PARSERS[verdict_kind]
        receipt_forms: dict[str, Callable[[object], str | ReceiptMalformed]] = {
            "well_formed": _status_only("well-formed receipt", "well_formed"),
            "malformed": ReceiptMalformed.from_json,
        }
        completeness: dict[str, Callable[[object], str]] = {
            status: _status_only("completeness", status)
            for status in ("complete", "not_complete", "not_checked")
        }
        checkpoint: dict[str, Callable[[object], str | CheckpointDiffers]] = {
            "matches": _status_only("matching checkpoint", "matches"),
            "differs": CheckpointDiffers.from_json,
            "not_checked": _status_only("unchecked checkpoint", "not_checked"),
        }
        program: dict[str, Callable[[object], str | ProgramDiffers]] = {
            "matches": _status_only("matching programme", "matches"),
            "differs": ProgramDiffers.from_json,
            "not_checked": _status_only("unchecked programme", "not_checked"),
        }
        evaluation: dict[
            str,
            Callable[
                [object], str | AnswerDiffers | QueryUnknown | EvaluationErrored | NotReEvaluated
            ],
        ] = {
            "reproduced": _status_only("reproduced answer", "reproduced"),
            "differs": AnswerDiffers.from_json,
            "query_unknown": QueryUnknown.from_json,
            "errored": EvaluationErrored.from_json,
            "not_re_evaluated": NotReEvaluated.from_json,
            "not_evaluated": _status_only("unevaluated answer", "not_evaluated"),
        }
        return cls(
            passes=data.flag("passes"),
            receipt=_by_status(data.raw("receipt"), "a receipt form", receipt_forms),
            verdict_kind=verdict_kind,
            evidence=PackVerificationReport.from_json(data.raw("evidence"), parse_verdict),
            completeness=_by_status(
                data.raw("completeness"), "a completeness finding", completeness
            ),
            checkpoint=_by_status(data.raw("checkpoint"), "a checkpoint finding", checkpoint),
            program=_by_status(data.raw("program"), "a programme finding", program),
            evaluation=_by_status(data.raw("evaluation"), "an evaluation finding", evaluation),
        )


def to_json(envelope: object) -> str:
    """A decoded envelope as JSON text for a person to read, a decimal as
    exact text. This is not the wire shape: no decoder or verifier reads
    it back."""
    return json.dumps(envelope, default=_plain)


def _plain(value: object) -> object:
    # Before the dataclass case: a duration prints as its wire text.
    if isinstance(value, values.Duration):
        return value.to_iso()
    if is_dataclass(value) and not isinstance(value, type):
        # One level at a time, so json.dumps brings each field back here.
        return {f.name: getattr(value, f.name) for f in fields(value)}
    if isinstance(value, Decimal):
        return values.encode_decimal(value)
    if isinstance(value, Fraction):
        return f"{value.numerator}/{value.denominator}"
    if isinstance(value, datetime):
        return values.encode_timestamp(value)
    if isinstance(value, date):
        return value.isoformat()
    raise TypeError(f"{type(value).__name__} is not an envelope value: {value!r}")


# ---- The generated view surface (`generate views --describe`) ----


@dataclass(frozen=True)
class ViewColumn:
    """One column of a generated view, in the view's order. A metadata
    column carries no Morpholog kind or position; a field carries both."""

    name: str
    role: str
    sql_type: str
    kind: str | None = None
    position: int | None = None

    @classmethod
    def from_json(cls, payload: object) -> ViewColumn:
        data = _strict(
            "view_column", payload, {"name", "role", "sql_type"}, {"kind", "position"}
        )
        return cls(
            name=data.text("name"),
            role=data.member("role", {"metadata", "field"}),
            sql_type=data.member(
                "sql_type",
                {
                    "text",
                    "numeric",
                    "date",
                    "timestamptz",
                    "interval",
                    "boolean",
                    "jsonb",
                    "uuid",
                    "bigint",
                    "integer",
                },
            ),
            kind=data.optional_text("kind"),
            position=data.optional_integer("position", minimum=0),
        )


@dataclass(frozen=True)
class ViewLookup:
    """A generated history lookup: the SQL function, in the view's schema,
    and the key fields it takes as parameters, in order. It returns one
    entity's rows of the history view."""

    function: str
    key: list[str] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> ViewLookup:
        data = _strict("view_lookup", payload, {"function", "key"})
        key = data.array("key", _key_item)
        if not key:
            raise EnvelopeError("view_lookup: key is empty")
        return cls(function=data.text("function"), key=key)


def _key_item(value: object) -> str:
    return _text("key field", value)


@dataclass(frozen=True)
class ViewDescription:
    """One generated view. ``identity`` lists the column sets whose values
    identify a row: the keys the programme guarantees, or every field when
    it declares none, leaving out any set holding a timestamp or a
    duration, whose columns keep microseconds; then the exact
    ``_morpholog_arguments`` column where the view has one. A derived view
    may have none. A ``history`` view holds the operations the audit
    log records on the predicate, and its identity is the operation's
    place in the log; ``lookups`` names a function per declared key that
    returns one entity's rows of it.

    A field is ``None`` where the stored value is not of its declared kind
    and unit, and ``_morpholog_shape_matches`` is false on that row. SQL's
    ``SUM`` passes over it, so a total is complete only where
    ``bool_and(_morpholog_shape_matches)`` is true. A derived view has
    ``_morpholog_error`` for this instead."""

    predicate: str
    view: str
    kind: str
    columns: list[ViewColumn] = field(default_factory=list)
    identity: list[list[str]] = field(default_factory=list)
    lookups: list[ViewLookup] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> ViewDescription:
        data = _strict(
            "view_description",
            payload,
            {"predicate", "view", "kind", "columns", "identity"},
            {"lookups"},
        )
        lookups = data.array("lookups", ViewLookup.from_json) if "lookups" in data else []
        return cls(
            predicate=data.text("predicate"),
            view=data.text("view"),
            kind=data.member("kind", {"base", "derived", "history"}),
            columns=data.array("columns", ViewColumn.from_json),
            identity=data.array("identity", lambda item: parse_list(item, _text_item)),
            lookups=lookups,
        )

    def single_key(self) -> str | None:
        """The one column a consumer may take as the row's identity: the
        column of the only single-column ``identity`` set, or ``None``
        when the view has none, several single-column sets, or only
        composite ones."""
        singles = [clause[0] for clause in self.identity if len(clause) == 1]
        return singles[0] if len(singles) == 1 else None


@dataclass(frozen=True)
class ViewLeftOut:
    """A derived claim the run was told to write no view of, since SQL
    cannot compute it, and why. `inspect derived` reads it."""

    derived: str
    reason: str

    @classmethod
    def from_json(cls, payload: object) -> ViewLeftOut:
        data = _strict("view_left_out", payload, {"derived", "reason"})
        return cls(derived=data.text("derived"), reason=data.text("reason"))


@dataclass(frozen=True)
class ViewSurface:
    """What `generate views --describe` wrote: the programme and model
    hash the deployed catalogue must carry, the schema, the catalogue and
    seal names, every view, and the derived claims left without one."""

    format: int
    programme: str
    model_hash: str
    schema: str
    catalog: str
    seal_table: str
    views: list[ViewDescription] = field(default_factory=list)
    left_out: list[ViewLeftOut] = field(default_factory=list)

    @classmethod
    def from_json(cls, payload: object) -> ViewSurface:
        data = _strict(
            "view_surface",
            payload,
            {
                "format",
                "programme",
                "model_hash",
                "schema",
                "catalog",
                "seal_table",
                "views",
                "left_out",
            },
        )
        if data.raw("format") != 6:
            raise EnvelopeError(
                f"view_surface: format {data.raw('format')!r} is not the 6 this client reads"
            )
        return cls(
            format=6,
            programme=data.text("programme"),
            model_hash=_hash(data, "model_hash"),
            schema=data.text("schema"),
            catalog=data.text("catalog"),
            seal_table=data.text("seal_table"),
            views=data.array("views", ViewDescription.from_json),
            left_out=data.array("left_out", ViewLeftOut.from_json),
        )


def _text_item(value: object) -> str:
    return _text("identity field", value)


def read_view_surface(path: str) -> ViewSurface:
    """Read a description `generate views --describe` wrote."""
    with open(path, encoding="utf-8") as handle:
        return ViewSurface.from_json(json.load(handle))


def catalogue_differences(
    surface: ViewSurface, catalogue_rows: list[tuple[str, str, str, str]]
) -> list[str]:
    """Why the deployed catalogue does not match ``surface``, or an empty
    list when it does. ``catalogue_rows`` are ``(model_hash,
    predicate_name, view_name, kind)`` read from ``surface.catalog`` in
    ``surface.schema``. The check is of identity and inventory: the model
    hash on every row, and the same views of the same kinds. It says
    nothing about the deployed definitions, which `morpholog audit verify
    --views-schema` proves against their seal."""
    differences: list[str] = []
    hashes = {row[0] for row in catalogue_rows}
    if not hashes:
        differences.append(
            "the catalogue has no rows, so no deployed model hash can be checked "
            f"against the description's {surface.model_hash}"
        )
    elif hashes != {surface.model_hash}:
        differences.append(
            f"catalogue model hash {sorted(hashes)} is not the description's {surface.model_hash}"
        )
    deployed = {(row[1], row[2], row[3]) for row in catalogue_rows}
    described = {(v.predicate, v.view, v.kind) for v in surface.views}
    for predicate, view, kind in sorted(described - deployed):
        differences.append(f"described view {view} ({kind} {predicate}) is not in the catalogue")
    for predicate, view, kind in sorted(deployed - described):
        differences.append(f"catalogue view {view} ({kind} {predicate}) is not described")
    return differences
