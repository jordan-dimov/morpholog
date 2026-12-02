"""The independent reference for exact arithmetic: Python's Fraction.

Generates one deterministic case set and writes it three ways, for the
kernel, the SQL fraction primitives and this reference to agree on. Each
case is a random expression over decimal literals with + - * / %,
sometimes wrapped in round(_, q), sometimes a long product or quotient
that meets the resource limit, and sometimes kept (stored, which needs a
decimal).

The expected result keeps three rules apart:
  the mathematics   the exact value, or "undefined" (a zero divisor);
  the resource limit "budget": a result whose reduced numerator or
                     denominator passes 4096 bits;
  materialisation   "not_decimal": a kept value no decimal holds (more
                     than 28 places, or a coefficient of 2^96 or more).

Writes, into OUTDIR:
  expected.tsv  id, kind (value|kept), want (N/D, a decimal, or ERROR),
                reason (value|undefined|budget|not_decimal)
  cases.sql     one query per case, giving id and result
  cases.morph   one transformation per case: `require (expr) = SENTINEL`,
                whose refusal carries the kernel's exact value, or, for a
                kept case, `let v = expr` then `admit Kept(v)`

Usage: python3 -I exact_oracle.py SEED COUNT OUTDIR
"""

import os
import random
import sys
from decimal import Decimal, localcontext
from fractions import Fraction

BUDGET = 2**4096
SENTINEL = Fraction(-777777, 1000)
SURFACE = {"add": "+", "sub": "-", "mul": "*", "div": "/", "rem": "%"}
# Decimal quanta, and quanta no decimal holds: a multiple of 1/3 may be
# a fraction itself, which only keeping refuses.
QUANTA = [(1, 100), (1, 10000), (1, 1), (5, 1), (1, 4), (1, 3), (2, 7), (5, 6)]

Value = Fraction | str


def literal(rng: random.Random, digits: int) -> tuple[str, str, Fraction]:
    scale = rng.randint(0, min(digits, 10))
    mantissa = rng.randint(1, 10**digits - 1)
    text = format(Decimal(mantissa).scaleb(-scale), "f")
    value = Fraction(Decimal(text))
    if rng.random() < 0.3:
        return f"morpholog.rat_v1('-{text}'::numeric)", f"(0 - {text})", -value
    return f"morpholog.rat_v1('{text}'::numeric)", text, value


def within_budget(value: Fraction) -> Value:
    if abs(value.numerator) >= BUDGET or value.denominator >= BUDGET:
        return "budget"
    return value


def truncated(a: Fraction, b: Fraction) -> int:
    q = a / b
    if q >= 0:
        return q.numerator // q.denominator
    return -((-q.numerator) // q.denominator)


def apply(op: str, left: Value, right: Value) -> Value:
    if isinstance(left, str):
        return left
    if isinstance(right, str):
        return right
    if op in ("div", "rem") and right == 0:
        return "undefined"
    if op == "add":
        return within_budget(left + right)
    if op == "sub":
        return within_budget(left - right)
    if op == "mul":
        return within_budget(left * right)
    if op == "div":
        return within_budget(left / right)
    return within_budget(left - right * truncated(left, right))


def tree(rng: random.Random, depth: int) -> tuple[str, str, Value]:
    if depth == 0 or rng.random() < 0.25:
        return literal(rng, rng.randint(1, 12))
    op = rng.choice(list(SURFACE))
    lsql, lsrc, lv = tree(rng, depth - 1)
    rsql, rsrc, rv = tree(rng, depth - 1)
    sql = f"morpholog.rat_{op}_v1({lsql}, {rsql})"
    return sql, f"({lsrc} {SURFACE[op]} {rsrc})", apply(op, lv, rv)


def chain(rng: random.Random) -> tuple[str, str, Value]:
    """A product or a quotient of about a hundred 12-digit factors: near
    4096 bits, on either side of the limit. Combined as a balanced tree,
    so its depth stays small."""
    op = rng.choice(["mul", "div"])
    level = [literal(rng, 12) for _ in range(rng.randint(90, 130))]
    while len(level) > 1:
        paired = []
        for i in range(0, len(level) - 1, 2):
            (lsql, lsrc, lv), (rsql, rsrc, rv) = level[i], level[i + 1]
            paired.append(
                (
                    f"morpholog.rat_{op}_v1({lsql}, {rsql})",
                    f"({lsrc} {SURFACE[op]} {rsrc})",
                    apply(op, lv, rv),
                )
            )
        if len(level) % 2:
            paired.append(level[-1])
        level = paired
    return level[0]


def quantum(rng: random.Random) -> tuple[str, str, Fraction]:
    n, d = rng.choice(QUANTA)
    q = Fraction(n, d)
    if q.denominator in (1, 4, 100, 10000):
        text = format(Decimal(n) / Decimal(d), "f")
        return f"morpholog.rat_v1('{text}'::numeric)", text, q
    sql = f"morpholog.rat_div_v1(morpholog.rat_v1({n}), morpholog.rat_v1({d}))"
    return sql, f"({n} / {d})", q


def tie(rng: random.Random, q: tuple[str, str, Fraction]) -> tuple[str, str, Value]:
    """Exactly halfway between two multiples of the quantum: (2k+1) q / 2."""
    qsql, qsrc, qv = q
    odd = 2 * rng.randint(-50, 50) + 1
    if odd < 0:
        osql, osrc = f"morpholog.rat_v1({odd})", f"(0 - {-odd})"
    else:
        osql, osrc = f"morpholog.rat_v1({odd})", str(odd)
    sql = f"morpholog.rat_div_v1(morpholog.rat_mul_v1({osql}, {qsql}), morpholog.rat_v1(2))"
    return sql, f"(({osrc} * {qsrc}) / 2)", odd * qv / 2


def round_away(value: Value, quantum: Fraction) -> Value:
    if isinstance(value, str):
        return value
    ratio = value / quantum
    k = truncated(value, quantum)
    if 2 * abs(ratio - k) >= 1:
        k += 1 if ratio > 0 else -1
    return within_budget(k * quantum)


def as_decimal(value: Fraction) -> str | None:
    d, twos, fives = value.denominator, 0, 0
    while d % 2 == 0:
        d //= 2
        twos += 1
    while d % 5 == 0:
        d //= 5
        fives += 1
    places = max(twos, fives)
    if d != 1 or places > 28:
        return None
    coefficient = value.numerator * 10**places // value.denominator
    if abs(coefficient) >= 2**96:
        return None
    with localcontext() as context:
        context.prec = 100
        return format(Decimal(coefficient).scaleb(-places), "f")


def expected(kind: str, value: Value) -> tuple[str, str]:
    if isinstance(value, str):
        return "ERROR", value
    if kind == "value":
        return f"{value.numerator}/{value.denominator}", "value"
    kept = as_decimal(value)
    if kept is None:
        return "ERROR", "not_decimal"
    return kept, "value"


def case(rng: random.Random, i: int) -> tuple[str, str, str]:
    """One case's expected row, SQL query and transformation."""
    q = quantum(rng)
    shape = rng.random()
    if shape < 0.05:
        sql, src, value = chain(rng)
    elif shape < 0.1:
        sql, src, value = tie(rng, q)
    else:
        sql, src, value = tree(rng, rng.randint(1, 5))
    if 0.05 <= shape < 0.1 or rng.random() < 0.2:
        sql = f"morpholog.rat_round_v1({sql}, {q[0]})"
        src = f"round({src}, {q[1]})"
        value = round_away(value, q[2])
    if rng.random() < 0.2:
        want, reason = expected("kept", value)
        query = f"SELECT {i}, COALESCE(morpholog.rat_decimal_v1({sql})::text, 'ERROR');"
        morph = f"transformation c{i}():\n    let v = {src}\n    admit Kept(v)\n"
        return f"{i}\tkept\t{want}\t{reason}", query, morph
    want, reason = expected("value", value)
    # The sentinel is never a value a case takes.
    assert value != SENTINEL
    query = f"SELECT {i}, COALESCE(array_to_string({sql}, '/'), 'ERROR');"
    morph = f"transformation c{i}():\n    require probe: {src} = (0 - 777.777)\n"
    return f"{i}\tvalue\t{want}\t{reason}", query, morph


def main() -> None:
    seed, count, outdir = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    rng = random.Random(seed)
    rows, queries = [], []
    morph = ["program exact_oracle\n", "predicate Kept(v: Decimal)\n"]
    for i in range(count):
        row, query, transformation = case(rng, i)
        rows.append(row)
        queries.append(query)
        morph.append(transformation)
    os.makedirs(outdir, exist_ok=True)
    with open(os.path.join(outdir, "expected.tsv"), "w") as f:
        f.write("\n".join(rows) + "\n")
    with open(os.path.join(outdir, "cases.sql"), "w") as f:
        f.write("\n".join(queries) + "\n")
    with open(os.path.join(outdir, "cases.morph"), "w") as f:
        f.write("\n".join(morph))


if __name__ == "__main__":
    main()
