-- Morpholog v0 PostgreSQL schema.
--
-- Tables: claims (admitted state), audit (causal log of committed
-- transformations), outbox (post-commit intents), rejections
-- (operational log of refused proposals).
--
-- A claim is an admitted assertion, not objective reality. It is
-- set-valued: identity is (predicate_name, arguments). The runtime
-- serialises arguments as a JSONB array of positional values; decimals
-- are serialised as JSON strings to avoid float-precision drift.
--
-- Functions prefer SQL-standard bodies (`RETURN expr`). They are bound
-- when the function is created, so nothing is looked up when a query
-- runs, and a caller needs no access to this schema. A string body is
-- parsed again as its caller, and a PL/pgSQL body resolves the names it
-- uses as its caller. Use PL/pgSQL where procedural execution gives a
-- concrete benefit, and name the benefit beside the function.


-- Apply in one transaction that stops at the first error:
--   psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -1 -f schema.sql
-- The file records at its end that the database is at the migration head,
-- and a half-applied schema must not say so. `morpholog init` applies it
-- that way from the binary.
CREATE SCHEMA IF NOT EXISTS morpholog;

SET search_path TO morpholog, public;


-- Which numbered migrations this database has had applied. A fresh
-- database created from this file is at the head by construction, and
-- the file records every migration it embodies at its end, so none is
-- run against it.
--
-- Deliberately plain substrate state rather than an admitted claim: the
-- claims table is itself created by this file, so the first migrations
-- could not be claims about a table that does not exist yet - and audit's
-- integrity should not rest on rows describing the substrate that stores
-- audit.
CREATE TABLE schema_migrations (
    version     integer      PRIMARY KEY,
    name        text         NOT NULL,
    applied_at  timestamptz  NOT NULL DEFAULT now()
);

-- The group roles this deployment's least-privilege floor grants to,
-- written by `init --least-privilege`. Roles belong to the whole cluster,
-- so a database names its own here, and `migrate` re-applies the floor to
-- these roles and no others. At most one row; none without the floor.
-- No executor role in a row recorded before the executor existed.
CREATE TABLE deployment_roles (
    singleton      boolean  PRIMARY KEY DEFAULT true CHECK (singleton),
    writer_role    text     NOT NULL,
    reader_role    text     NOT NULL,
    executor_role  text
);


-- Who may assert every actor on this deployment. Open, a proposal may
-- name any actor nobody restricted; closed, every actor needs a grant,
-- and the root actor is asserted by its root login alone, the trust
-- anchor the first grants are admitted under. The login is held by OID
-- as well as name, so a role dropped and made again is not trusted.
-- Exactly one row, written by the owner; a deployment's roles may only
-- read it, and a proposal on a deployment without it is refused.
CREATE TABLE deployment_identity (
    singleton       boolean      PRIMARY KEY DEFAULT true CHECK (singleton),
    closed          boolean      NOT NULL DEFAULT false,
    root_actor      text,
    root_login      text,
    root_login_oid  oid,
    closed_at       timestamptz,
    closed_by       text,
    CHECK (num_nonnulls(root_actor, root_login, root_login_oid, closed_at, closed_by)
           = CASE WHEN closed THEN 5 ELSE 0 END)
);
INSERT INTO deployment_identity DEFAULT VALUES;

-- The digest keys are built from. Keying on the value itself put a
-- silent ceiling on argument size: a btree index row may not exceed 2704
-- bytes, so a long enough argument (an embedder's free-text statement)
-- was refused by the index, never by a rule. The digest of the canonical
-- jsonb text is fixed-width. It follows the text, so two spellings of one
-- figure have two digests: take it of a value_key_v1, where they have
-- one. SHA-256 collision resistance is assumed, as the audit tree already
-- assumes it.
--
-- IMMUTABLE although convert_to is marked stable: its only hidden input
-- is the database encoding, fixed for the database's life. The plain
-- text-to-bytea cast cannot be used here - it parses backslash escapes
-- and refuses the `\"` every quoted string produces.
--
-- PL/pgSQL, so the planner never tries to inline it. It cannot inline a
-- body that calls a stable function, and PostgreSQL 19 retries for every
-- index on every plan (bug #19936). The built-ins are qualified, so the
-- caller's search_path cannot reach them.
CREATE FUNCTION claim_digest(args jsonb) RETURNS bytea
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    RETURN pg_catalog.sha256(pg_catalog.convert_to(args::text, 'UTF8'));
END
$$;

-- Nanoseconds since the Unix epoch of a stored timestamp argument, the
-- coordinate the compiled checks order instants by. The stored text is
-- jiff's (four-digit years, or signed six-digit ones outside 0000-9999;
-- a fraction only when non-zero, trailing zeros trimmed), which neither
-- sorts as text nor survives `timestamptz` (microseconds, 4713 BC floor).
-- The calendar repeats every 400 years, so 10,000 years later every year
-- the codec writes is one PostgreSQL's own calendar holds. Takes the whole
-- tagged value: another tag is NULL, so the check reports the kernel's
-- kind error; a timestamp whose text is not the codec's is an error.
CREATE FUNCTION timestamp_nanos(v jsonb) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    s text := v ->> 'value';
    c text;
    month_start date;
    day date;
BEGIN
    IF v ->> 'type' IS DISTINCT FROM 'timestamp' THEN
        RETURN NULL;
    END IF;
    IF (s ~ '^([0-9]{4}|-00(?!0000)[0-9]{4})-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\.[0-9]{1,9})?Z$') IS NOT TRUE THEN
        RAISE EXCEPTION 'not a stored timestamp: %', s;
    END IF;
    -- From the month on: `MM-DDTHH:MM:SS`, the fraction and `Z`.
    c := substr(s, CASE WHEN s LIKE '-%' THEN 9 ELSE 6 END);
    month_start := make_date(left(s, length(s) - length(c) - 1)::int + 10000, left(c, 2)::int, 1);
    day := month_start + substr(c, 4, 2)::int - 1;
    IF day >= month_start + interval '1 month' THEN
        RAISE EXCEPTION 'not a stored timestamp: %', s;
    END IF;
    RETURN ((day - make_date(11970, 1, 1))::bigint * 86400 + substr(c, 7, 2)::int * 3600
            + substr(c, 10, 2)::int * 60 + substr(c, 13, 2)::int)::numeric * 1000000000
        + rpad(rtrim(substr(c, 16), 'Z'), 9, '0')::int;
END
$$;

COMMENT ON FUNCTION timestamp_nanos(jsonb) IS 'morpholog timestamp coordinate v1';

-- The coordinate the compiled checks order civil dates by: the year,
-- month and day as one integer, `year * 10000 + month * 100 + day`,
-- monotone in the civil fields and true to the signed six-digit years the
-- codec writes outside 0000-9999, which neither text order nor a `date`
-- cast would keep. Takes the whole tagged value: another tag is NULL, so
-- the check reports the kernel's kind error; a date whose text is not the
-- codec's is an error.
CREATE FUNCTION date_ordinal(v jsonb) RETURNS integer
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    written text;
    n integer;
    m text[];
    y integer;
    mo integer;
    d integer;
BEGIN
    IF v ->> 'type' IS DISTINCT FROM 'date' THEN
        RETURN NULL;
    END IF;
    -- Most dates: a four-digit year, on a day every month has. Read without
    -- the regular expressions below, which cost more than the rest of a
    -- comparison.
    written := v ->> 'value';
    IF translate(written, '123456789', '000000000') COLLATE "C" = '0000-00-00' THEN
        n := replace(written, '-', '')::integer;
        IF n / 100 % 100 BETWEEN 1 AND 12 AND n % 100 BETWEEN 1 AND 28 THEN
            RETURN n;
        END IF;
    END IF;
    m := regexp_match(v ->> 'value', '^(-?[0-9]{4,6})-([0-9]{2})-([0-9]{2})$');
    IF m IS NULL THEN
        RAISE EXCEPTION 'not a stored date: %', v ->> 'value';
    END IF;
    y := m[1]::integer;
    mo := m[2]::integer;
    d := m[3]::integer;
    -- The codec writes only dates jiff holds: years -9999 to 9999, four
    -- digits inside 0000-9999 and signed six outside, real calendar days.
    IF y < -9999 OR y > 9999
       OR m[1] !~ '^([0-9]{4}|-[0-9]{6})$' OR (m[1] ~ '^-' AND y = 0)
       OR mo < 1 OR mo > 12 OR d < 1
       OR d > (CASE mo
                 WHEN 2 THEN (CASE WHEN y % 4 = 0 AND (y % 100 <> 0 OR y % 400 = 0) THEN 29 ELSE 28 END)
                 WHEN 4 THEN 30 WHEN 6 THEN 30 WHEN 9 THEN 30 WHEN 11 THEN 30
                 ELSE 31 END)
    THEN
        RAISE EXCEPTION 'not a stored date: %', v ->> 'value';
    END IF;
    RETURN y * 10000 + mo * 100 + d;
END
$$;

COMMENT ON FUNCTION date_ordinal(jsonb) IS 'morpholog date coordinate v1';

-- A decimal the kernel can hold, from an exact numeric: rounded half to
-- even to the largest scale at most 28 whose mantissa fits in 96 bits,
-- NULL when even scale 0 does not fit. The kernel's addition,
-- subtraction and multiplication are the exact result fitted this way,
-- so the compiled checks compute `a + b` as `decimal_fit_v1(a + b)`.
CREATE FUNCTION decimal_fit_v1(x numeric) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    bound constant numeric := 79228162514264337593543950336;
    shifted numeric;
    q numeric;
    r numeric;
BEGIN
    IF min_scale(x) <= 28 AND abs(x) * ('1e' || min_scale(x))::numeric < bound THEN
        RETURN x;
    END IF;
    FOR s IN REVERSE 28..0 LOOP
        shifted := x * ('1e' || s)::numeric;
        q := trunc(shifted);
        r := abs(shifted - q);
        IF r > 0.5 OR (r = 0.5 AND mod(q, 2) <> 0) THEN
            q := q + sign(x);
        END IF;
        IF abs(q) < bound THEN
            RETURN q * ('1e-' || s)::numeric;
        END IF;
    END LOOP;
    RETURN NULL;
END
$$;

COMMENT ON FUNCTION decimal_fit_v1(numeric) IS 'morpholog decimal fit v1';

-- Retired: only a view generated before semantics version 9 calls it,
-- and such a view must be generated again, since a quotient is now
-- exact. Kept, so the view fails naming the fix.
CREATE FUNCTION decimal_div_v1(a numeric, b numeric) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    RAISE EXCEPTION 'a view generated before semantics version 9 divides here, rounding a quotient to 28 places; regenerate it with `morpholog generate views` and apply it again';
END
$$;

COMMENT ON FUNCTION decimal_div_v1(numeric, numeric) IS 'morpholog decimal division v1 retired';

-- The kernel's `round(v, q)`, step by step: each step is fitted as the
-- kernel's own operations are, and the away-from-zero result is needed
-- only when it wins, so one that does not fit is no error when the
-- toward-zero result is chosen. NULL where the kernel errs.
CREATE FUNCTION decimal_round_v1(v numeric, q numeric) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    rem numeric;
    toward numeric;
    away numeric;
    doubled numeric;
BEGIN
    IF q <= 0 THEN
        RETURN NULL;
    END IF;
    rem := mod(v, q);
    IF rem = 0 THEN
        RETURN v;
    END IF;
    toward := morpholog.decimal_fit_v1(v - rem);
    IF toward IS NULL THEN
        RETURN NULL;
    END IF;
    IF v < 0 THEN
        away := morpholog.decimal_fit_v1(toward - q);
    ELSE
        away := morpholog.decimal_fit_v1(toward + q);
    END IF;
    doubled := morpholog.decimal_fit_v1(abs(rem) + abs(rem));
    IF doubled IS NULL OR doubled >= q THEN
        RETURN away;
    END IF;
    RETURN toward;
END
$$;

COMMENT ON FUNCTION decimal_round_v1(numeric, numeric) IS 'morpholog decimal round v1';

-- An exact result where a decimal holds it, NULL otherwise: the
-- kernel's `+`, `-`, `*` and `%` refuse rather than round, so the
-- compiled checks compute `a * b` as `decimal_exact_v1(a * b)`. Trailing
-- zeros do not count against the digits.
CREATE FUNCTION decimal_exact_v1(x numeric) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    IF min_scale(x) <= 28 AND abs(x) * ('1e' || min_scale(x))::numeric < 79228162514264337593543950336 THEN
        RETURN x;
    END IF;
    RETURN NULL;
END
$$;
COMMENT ON FUNCTION decimal_exact_v1(numeric) IS 'morpholog decimal exact v1';

-- The kernel's `round(v, q)` over exact steps: the nearest multiple,
-- halves away from zero, NULL only when that multiple is not a decimal.
-- An unchosen candidate outside the range does not matter.
CREATE FUNCTION decimal_round_v2(v numeric, q numeric) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    rem numeric;
    toward numeric;
    away numeric;
BEGIN
    IF q <= 0 THEN
        RETURN NULL;
    END IF;
    rem := mod(v, q);
    IF rem = 0 THEN
        RETURN v;
    END IF;
    toward := v - rem;
    IF v < 0 THEN
        away := toward - q;
    ELSE
        away := toward + q;
    END IF;
    IF abs(rem) + abs(rem) >= q THEN
        RETURN morpholog.decimal_exact_v1(away);
    END IF;
    RETURN morpholog.decimal_exact_v1(toward);
END
$$;
COMMENT ON FUNCTION decimal_round_v2(numeric, numeric) IS 'morpholog decimal round v2';

-- The kernel's `min` of two decimals: strict, so a failed argument is
-- never skipped, as `LEAST` would skip it.
CREATE FUNCTION decimal_min_v1(a numeric, b numeric) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    IF a <= b THEN
        RETURN a;
    END IF;
    RETURN b;
END
$$;

COMMENT ON FUNCTION decimal_min_v1(numeric, numeric) IS 'morpholog decimal min v1';

-- The kernel's `max` of two decimals: strict, as `decimal_min_v1` is.
CREATE FUNCTION decimal_max_v1(a numeric, b numeric) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    IF a >= b THEN
        RETURN a;
    END IF;
    RETURN b;
END
$$;

COMMENT ON FUNCTION decimal_max_v1(numeric, numeric) IS 'morpholog decimal max v1';

-- Reduced, sign on the numerator, NULL past the budget: the kernel's
-- `Fraction::new`. A reduced numerator or denominator of more than 4096
-- bits is out of budget: |x| >= 2^4096.
CREATE FUNCTION rat_norm_v1(n numeric, d numeric) RETURNS numeric[]
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    budget constant numeric := 2::numeric ^ 4096;
    g numeric;
BEGIN
    IF d = 0 THEN
        RETURN NULL;
    END IF;
    g := gcd(n, d);
    IF g > 1 THEN
        n := div(n, g);
        d := div(d, g);
    END IF;
    IF d < 0 THEN
        n := -n;
        d := -d;
    END IF;
    IF abs(n) >= budget OR d >= budget THEN
        RETURN NULL;
    END IF;
    RETURN ARRAY[trunc(n), trunc(d)];
END
$$;
COMMENT ON FUNCTION rat_norm_v1(numeric, numeric) IS 'morpholog rat norm v1';

-- A decimal as a fraction: its units over a power of ten.
CREATE FUNCTION rat_v1(x numeric) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(x * (10::numeric ^ scale(x)), 10::numeric ^ scale(x));
COMMENT ON FUNCTION rat_v1(numeric) IS 'morpholog rat v1';

-- A live view's exact `numeric` held to the budget: the value, or NULL
-- where its reduced numerator or denominator passes 4096 bits, as the
-- kernel's `Fraction::new`. Under 10^600 with at most 600 places it is
-- within the budget, so the exact test runs only past that.
CREATE FUNCTION dec_budget_v1(x numeric) RETURNS numeric
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE
        WHEN abs(x) < 1e600 AND scale(x) <= 600 THEN x
        WHEN morpholog.rat_v1(x) IS NOT NULL THEN x
    END;
COMMENT ON FUNCTION dec_budget_v1(numeric) IS 'morpholog dec budget v1';

CREATE FUNCTION rat_add_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[2] + b[1] * a[2], a[2] * b[2]);
COMMENT ON FUNCTION rat_add_v1(numeric[], numeric[]) IS 'morpholog rat add v1';

CREATE FUNCTION rat_sub_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[2] - b[1] * a[2], a[2] * b[2]);
COMMENT ON FUNCTION rat_sub_v1(numeric[], numeric[]) IS 'morpholog rat sub v1';

CREATE FUNCTION rat_mul_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[1], a[2] * b[2]);
COMMENT ON FUNCTION rat_mul_v1(numeric[], numeric[]) IS 'morpholog rat mul v1';

-- NULL on a zero divisor, through rat_norm_v1's zero denominator.
CREATE FUNCTION rat_div_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[2], a[2] * b[1]);
COMMENT ON FUNCTION rat_div_v1(numeric[], numeric[]) IS 'morpholog rat div v1';

-- The remainder with the dividend's sign, a - b * trunc(a / b), as the
-- kernel's `Fraction::rem`. `div` truncates toward zero.
-- PL/pgSQL: a view calls a SQL body here, row by row, at a third more
-- per read.
CREATE FUNCTION rat_rem_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    budget constant numeric := 2::numeric ^ 4096;
    n numeric;
    d numeric;
    g numeric;
BEGIN
    IF b[1] = 0 THEN
        RETURN NULL;
    END IF;
    n := a[1] * b[2] - div(a[1] * b[2], a[2] * b[1]) * b[1] * a[2];
    d := a[2] * b[2];
    -- rat_norm_v1, written out: a call by name would be resolved as the
    -- view's reader.
    IF d = 0 THEN
        RETURN NULL;
    END IF;
    g := gcd(n, d);
    IF g > 1 THEN
        n := div(n, g);
        d := div(d, g);
    END IF;
    IF d < 0 THEN
        n := -n;
        d := -d;
    END IF;
    IF abs(n) >= budget OR d >= budget THEN
        RETURN NULL;
    END IF;
    RETURN ARRAY[trunc(n), trunc(d)];
END
$$;
COMMENT ON FUNCTION rat_rem_v1(numeric[], numeric[]) IS 'morpholog rat rem v1';

-- -1, 0 or 1: the denominators are positive, so cross-multiplying orders.
CREATE FUNCTION rat_cmp_v1(a numeric[], b numeric[]) RETURNS integer
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT sign(a[1] * b[2] - b[1] * a[2])::integer
$$;
COMMENT ON FUNCTION rat_cmp_v1(numeric[], numeric[]) IS 'morpholog rat cmp v1';

-- The kernel's `abs`, `min` and `max` over exact values: strict, so a
-- failed argument is never skipped. Equal values are the same array.
CREATE FUNCTION rat_abs_v1(a numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT ARRAY[abs(a[1]), a[2]]
$$;
COMMENT ON FUNCTION rat_abs_v1(numeric[]) IS 'morpholog rat abs v1';

CREATE FUNCTION rat_min_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN morpholog.rat_cmp_v1(a, b) <= 0 THEN a ELSE b END;
COMMENT ON FUNCTION rat_min_v1(numeric[], numeric[]) IS 'morpholog rat min v1';

CREATE FUNCTION rat_max_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN morpholog.rat_cmp_v1(a, b) >= 0 THEN a ELSE b END;
COMMENT ON FUNCTION rat_max_v1(numeric[], numeric[]) IS 'morpholog rat max v1';

-- The multiple of q nearest to a, halves away from zero: the kernel's
-- `round`. NULL for a quantum that is not positive and past the budget.
-- PL/pgSQL: a view calls a SQL body here, row by row, at a third more
-- per read.
CREATE FUNCTION rat_round_v1(a numeric[], q numeric[]) RETURNS numeric[]
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    budget constant numeric := 2::numeric ^ 4096;
    rn numeric := a[1] * q[2];
    rd numeric := a[2] * q[1];
    k numeric;
    n numeric;
    d numeric;
    g numeric;
BEGIN
    IF q[1] <= 0 THEN
        RETURN NULL;
    END IF;
    k := div(rn, rd);
    IF 2 * abs(rn - k * rd) >= rd THEN
        k := k + sign(rn);
    END IF;
    n := k * q[1];
    d := q[2];
    -- rat_norm_v1, written out: a call by name would be resolved as the
    -- view's reader.
    IF d = 0 THEN
        RETURN NULL;
    END IF;
    g := gcd(n, d);
    IF g > 1 THEN
        n := div(n, g);
        d := div(d, g);
    END IF;
    IF d < 0 THEN
        n := -n;
        d := -d;
    END IF;
    IF abs(n) >= budget OR d >= budget THEN
        RETURN NULL;
    END IF;
    RETURN ARRAY[trunc(n), trunc(d)];
END
$$;
COMMENT ON FUNCTION rat_round_v1(numeric[], numeric[]) IS 'morpholog rat round v1';

-- The decimal holding exactly this value, else NULL: a denominator of
-- twos and fives only, at most 28 places, a coefficient under 2^96. The
-- smallest scale that holds it, as the kernel's `demote`.
CREATE FUNCTION rat_decimal_v1(a numeric[]) RETURNS numeric
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    bound constant numeric := 79228162514264337593543950336;
    d numeric := a[2];
    twos integer := 0;
    fives integer := 0;
    s integer;
    coefficient numeric;
BEGIN
    WHILE mod(d, 2) = 0 LOOP
        d := div(d, 2);
        twos := twos + 1;
    END LOOP;
    WHILE mod(d, 5) = 0 LOOP
        d := div(d, 5);
        fives := fives + 1;
    END LOOP;
    IF d <> 1 THEN
        RETURN NULL;
    END IF;
    s := greatest(twos, fives);
    IF s > 28 THEN
        RETURN NULL;
    END IF;
    coefficient := div(a[1] * (10::numeric ^ s), a[2]);
    IF abs(coefficient) >= bound THEN
        RETURN NULL;
    END IF;
    RETURN round(coefficient * ('1e-' || s)::numeric, s);
END
$$;
COMMENT ON FUNCTION rat_decimal_v1(numeric[]) IS 'morpholog rat decimal v1';

-- An exact value as the kernel's tagged form, for an error report: a
-- decimal or a quantity where a decimal holds it, else a fraction.
CREATE FUNCTION rat_tagged_v1(a numeric[], u text) RETURNS jsonb
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE
        WHEN a IS NULL THEN NULL::jsonb
        WHEN morpholog.rat_decimal_v1(a) IS NOT NULL AND u IS NULL THEN
            jsonb_build_object('type', 'decimal', 'value', trim_scale(morpholog.rat_decimal_v1(a))::text)
        WHEN morpholog.rat_decimal_v1(a) IS NOT NULL THEN
            jsonb_build_object('type', 'quantity', 'value', jsonb_build_object('amount', trim_scale(morpholog.rat_decimal_v1(a))::text, 'unit', u))
        WHEN u IS NULL THEN
            jsonb_build_object('type', 'fraction', 'value', jsonb_build_object('numerator', trim_scale(a[1])::text, 'denominator', trim_scale(a[2])::text))
        ELSE
            jsonb_build_object('type', 'fraction', 'value', jsonb_build_object('numerator', trim_scale(a[1])::text, 'denominator', trim_scale(a[2])::text, 'unit', u))
    END;
COMMENT ON FUNCTION rat_tagged_v1(numeric[], text) IS 'morpholog rat tagged v1';

-- An exact total, as the kernel's `ExactSum`: the state is a numerator
-- over the least common multiple of the terms' reduced denominators,
-- reduced only at the end. That common denominator is the budget's
-- measure: it never shrinks and does not depend on the order of the
-- rows, so a sum whose terms' common denominator passes 4096 bits is
-- NULL (an error) in every order, even if it totals zero, and no row
-- costs more than full-width arithmetic. The numerator is not held to
-- the budget, so cancelling terms never fail in one order and pass in
-- another. Not strict: a NULL term is an erroneous row, and it makes
-- the whole total NULL, never silently drops out. The empty total is
-- zero.
CREATE FUNCTION rat_sum_step_v1(state numeric[], term numeric[]) RETURNS numeric[]
    LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE
AS $$
DECLARE
    budget constant numeric := 2::numeric ^ 4096;
    g numeric;
    widen numeric;
BEGIN
    IF state IS NULL OR term IS NULL THEN
        RETURN NULL;
    END IF;
    IF term[2] = state[2] THEN
        RETURN ARRAY[state[1] + term[1], state[2]];
    END IF;
    g := gcd(state[2], term[2]);
    widen := div(term[2], g);
    IF widen = 1 THEN
        RETURN ARRAY[state[1] + term[1] * div(state[2], term[2]), state[2]];
    END IF;
    IF state[2] * widen >= budget THEN
        RETURN NULL;
    END IF;
    RETURN ARRAY[state[1] * widen + term[1] * div(state[2], g), state[2] * widen];
END
$$;
COMMENT ON FUNCTION rat_sum_step_v1(numeric[], numeric[]) IS 'morpholog rat sum step v1';

CREATE FUNCTION rat_sum_final_v1(state numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE WHEN state IS NULL THEN NULL ELSE morpholog.rat_norm_v1(state[1], state[2]) END;
COMMENT ON FUNCTION rat_sum_final_v1(numeric[]) IS 'morpholog rat sum final v1';

CREATE AGGREGATE rat_sum_v1(numeric[]) (
    SFUNC = rat_sum_step_v1,
    STYPE = numeric[],
    FINALFUNC = rat_sum_final_v1,
    INITCOND = '{0,1}'
);
COMMENT ON AGGREGATE rat_sum_v1(numeric[]) IS 'morpholog rat sum v1';

-- The one equality the compiled checks compare stored values by: a key
-- that is equal exactly when the kernel says two values are equal, for
-- every value the codec writes. Decimals and quantity amounts lose their
-- scale (1.0 and 1.00 are one value); a quantity's unit rides beside its
-- amount; subjects, bools, dates, timestamps and durations keep their
-- text, which the codec writes canonically; a collection's key is its
-- elements' keys; a value of a kind this version does not know keeps its
-- payload whole. Versioned in its name because an expression index is
-- built over its digest: a key with other semantics is a new function,
-- so the index expression changes with it and provisioning rebuilds.
--
-- PL/pgSQL: a SQL body costs several times as much a call. A collection
-- is walked with explicit stacks, not by recursion, so the body names no
-- function of this schema and a view's reader needs no access to it. The
-- walk visits elements in order, computing each scalar's key on the
-- visit, so a malformed value raises what the recursive definition did.
CREATE FUNCTION value_key_v1(v jsonb) RETURNS jsonb
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    pending jsonb[];
    np int;
    sizes int[];
    leaves jsonb[];
    nv int;
    keys jsonb[];
    nk int;
    children jsonb[];
    node jsonb;
    items jsonb;
    tag text;
    n int;
BEGIN
    IF jsonb_typeof(v) <> 'object' OR v ->> 'type' IS NULL THEN
        RETURN jsonb_build_array('raw', v);
    END IF;
    tag := v ->> 'type';
    IF tag = 'decimal' THEN
        RETURN jsonb_build_array(tag, trim_scale((v ->> 'value')::numeric)::text);
    ELSIF tag = 'quantity' THEN
        RETURN jsonb_build_array(tag, v -> 'value' ->> 'unit', trim_scale((v -> 'value' ->> 'amount')::numeric)::text);
    ELSIF tag <> 'collection' THEN
        RETURN jsonb_build_array(tag, v -> 'value');
    END IF;
    pending := ARRAY[v];
    np := 1;
    sizes := '{}';
    leaves := '{}';
    nv := 0;
    keys := '{}';
    nk := 0;
    WHILE np > 0 LOOP
        node := pending[np];
        np := np - 1;
        nv := nv + 1;
        tag := CASE WHEN jsonb_typeof(node) = 'object' THEN node ->> 'type' END;
        IF tag = 'collection' THEN
            items := node -> 'value';
            IF jsonb_typeof(items) = 'object' THEN
                RAISE EXCEPTION 'cannot extract elements from an object' USING ERRCODE = '22023';
            ELSIF jsonb_typeof(items) <> 'array' THEN
                RAISE EXCEPTION 'cannot extract elements from a scalar' USING ERRCODE = '22023';
            END IF;
            n := coalesce(jsonb_array_length(items), 0);
            sizes[nv] := n;
            FOR k IN REVERSE n - 1 .. 0 LOOP
                np := np + 1;
                pending[np] := items -> k;
            END LOOP;
        ELSE
            sizes[nv] := NULL;
            leaves[nv] := CASE
                WHEN tag IS NULL THEN jsonb_build_array('raw', node)
                WHEN tag = 'decimal' THEN jsonb_build_array(tag, trim_scale((node ->> 'value')::numeric)::text)
                WHEN tag = 'quantity' THEN jsonb_build_array(tag, node -> 'value' ->> 'unit', trim_scale((node -> 'value' ->> 'amount')::numeric)::text)
                ELSE jsonb_build_array(tag, node -> 'value')
            END;
        END IF;
    END LOOP;
    FOR i IN REVERSE nv .. 1 LOOP
        n := sizes[i];
        nk := nk + 1;
        IF n IS NULL THEN
            keys[nk] := leaves[i];
        ELSE
            -- The elements' keys are the last n, the first element's on top.
            children := '{}';
            FOR j IN 1 .. n LOOP
                children[j] := keys[nk - j];
            END LOOP;
            nk := nk - n;
            keys[nk] := jsonb_build_array('collection', to_jsonb(children));
        END IF;
    END LOOP;
    RETURN keys[1];
END
$$;

COMMENT ON FUNCTION value_key_v1(jsonb) IS 'morpholog value key v1';

-- The key of a claim's arguments: two claims of one predicate have one key
-- exactly when the kernel says they are equal, so a figure written `1` and
-- `1.0` is one claim. The arguments are keyed as the collection they are:
-- value_key_v1 reads a kind from a value's tag, and gives a bare array
-- back as it was written.
CREATE FUNCTION claim_key_v1(args jsonb) RETURNS bytea
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    RETURN morpholog.claim_digest(morpholog.value_key_v1(
        pg_catalog.jsonb_build_object('type', 'collection', 'value', args)));
END
$$;
COMMENT ON FUNCTION claim_key_v1(jsonb) IS 'morpholog claim key v1';

-- Admitted state. Each row is one admitted claim.
-- The primary key enforces set semantics: assert C where C is
-- already present is a no-op; retract C where C is missing fails.
-- Identity is the predicate and the arguments by value; arguments_hash is
-- its fixed-width form - see claim_key_v1. The arguments keep the digits
-- they were first written with.
CREATE TABLE claims (
    predicate_name  text        NOT NULL,
    arguments       jsonb       NOT NULL CHECK (jsonb_typeof(arguments) = 'array'),
    arguments_hash  bytea       NOT NULL GENERATED ALWAYS AS (claim_key_v1(arguments)) STORED,
    asserted_in     uuid        NOT NULL,
    asserted_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (predicate_name, arguments_hash)
);

-- Find all claims admitted by a given transition.
CREATE INDEX claims_asserted_in ON claims (asserted_in);


-- One row per committed transformation. Rejected proposals produce
-- no audit row - they are recorded in `rejections` below, which is
-- operational evidence, never part of this legitimacy-grade record.
CREATE TABLE audit (
    transition_id        uuid         PRIMARY KEY,        -- UUIDv7, app-generated
    transformation_name  text         NOT NULL,
    arguments            jsonb        NOT NULL CHECK (jsonb_typeof(arguments) = 'array'),
    -- The actor under whose authority this transition was proposed.
    -- JSONB-encoded EvalValue (typically Subject); the codec writes
    -- {"type":"subject","value":"..."} for the v0 actor shape.
    actor                jsonb        NOT NULL,
    invariant_epoch      int          NOT NULL,           -- v0: always 1
    invariants_checked   jsonb        NOT NULL,           -- [{name, version}]
    asserted_claims      jsonb        NOT NULL,           -- JSONB array of {predicate, args} objects
    retracted_claims     jsonb        NOT NULL,           -- JSONB array of {predicate, args} objects
    emitted_intents      jsonb        NOT NULL,           -- summary; rows in outbox
    committed_at         timestamptz  NOT NULL DEFAULT now(),
    -- How the actor identity was established, e.g.
    -- {"mode":"gateway","authenticated_by":"<login role>"} - the
    -- attestation lineage the runtime records for every commit. A
    -- fresh database refuses unattested rows outright; a database
    -- upgraded from before attestation keeps its historical rows NULL
    -- (their original Merkle leaf encoding depends on it - never
    -- backfill) while the migration's NOT VALID constraint refuses
    -- any NEW unattested row, so attestation is a one-way boundary,
    -- not a per-row option.
    attestation          jsonb        CHECK (jsonb_typeof(attestation) = 'object'),
    -- Named like the migration's constraint so fresh and upgraded
    -- databases enforce the boundary identically (and describe the
    -- column identically to the compile-time query checks); on an
    -- upgraded database the constraint is NOT VALID, exempting only
    -- the pre-attestation rows.
    CONSTRAINT audit_attestation_required CHECK (attestation IS NOT NULL),
    -- The transformation's parameter names, in declaration order, one
    -- per argument: stamped at commit so a row names its own signature
    -- after the act that wrote it is retired. Part of the Merkle leaf
    -- for the rows that carry it (the self-describing leaf encoding, chosen by the
    -- field's presence like the attestation's). Nullable at the column
    -- for the same reason as `attestation`: an upgraded database keeps
    -- its historical rows NULL - never backfill - while the named
    -- constraint (NOT VALID on an upgrade) refuses every new unstamped
    -- row.
    parameters           jsonb,
    CONSTRAINT audit_parameters_shape CHECK (
        parameters IS NULL
        OR (jsonb_typeof(parameters) = 'array'
            AND jsonb_array_length(parameters) = jsonb_array_length(arguments))
    ),
    CONSTRAINT audit_parameters_required CHECK (parameters IS NOT NULL),
    -- The canonical hash of the whole programme that admitted the row
    -- (`morpholog hash`): the join key back to the exact rulebook. Part
    -- of the Merkle leaf for the rows that carry it, chosen by presence
    -- like the fields above, and only on a row that carries them. Nullable
    -- for the same reason: never backfill.
    model_hash           text,
    CONSTRAINT audit_model_hash_shape CHECK (
        model_hash IS NULL
        OR (model_hash ~ '^sha256:[0-9a-f]{64}$'
            AND attestation IS NOT NULL
            AND parameters IS NOT NULL)
    ),
    CONSTRAINT audit_model_hash_required CHECK (model_hash IS NOT NULL),
    -- The version of the kernel's semantics that decided the row
    -- (`SEMANTICS_VERSION`): with `model_hash`, which rules under which
    -- contract. A u32, so bigint holds its whole range. Part of the leaf,
    -- chosen by presence, and only on a row that names its programme.
    -- Nullable for the same reason: never backfill.
    semantics_version    bigint,
    CONSTRAINT audit_semantics_version_shape CHECK (
        semantics_version IS NULL
        OR (semantics_version BETWEEN 1 AND 4294967295
            AND model_hash IS NOT NULL)
    ),
    CONSTRAINT audit_semantics_version_required CHECK (semantics_version IS NOT NULL),
    -- The subjects the act drew from `new Subject()`, in draw order: the
    -- one input to the decision nothing else records. Empty when it drew
    -- none. Part of the leaf, chosen by presence, and only on a row that
    -- names its semantics. Nullable for the same reason: never backfill.
    drawn_subjects       jsonb,
    CONSTRAINT audit_drawn_subjects_shape CHECK (
        drawn_subjects IS NULL
        OR (jsonb_typeof(drawn_subjects) = 'array'
            AND NOT jsonb_path_exists(drawn_subjects, 'strict $[*] ? (@.type() != "string")')
            AND semantics_version IS NOT NULL)
    ),
    CONSTRAINT audit_drawn_subjects_required CHECK (drawn_subjects IS NOT NULL),
    -- The canonical order, from the `audit_order` trigger: the order the
    -- transaction drew, the act's place within it, and the ordered
    -- timestamp, strictly increasing with the order. A row from before
    -- the order existed keeps 0, 0 and no timestamp.
    audit_order          bigint       NOT NULL DEFAULT 0,
    act_ordinal          int          NOT NULL DEFAULT 0,
    ordered_at           timestamptz,
    -- The row operations the commit performed on the claims table, in
    -- execution order: `del`, `ins` or `noop`. The activation record's
    -- are the baseline.
    operations           jsonb        CONSTRAINT audit_operations_array
                                      CHECK (jsonb_typeof(operations) = 'array'),
    CONSTRAINT audit_order_all_or_none CHECK (
        (operations IS NULL) = (audit_order = 0)
        AND (operations IS NULL) = (ordered_at IS NULL)
        AND (audit_order > 0 OR act_ordinal = 0)
    ),
    CONSTRAINT audit_activation_attested CHECK (
        (transformation_name IN ('morpholog.activate', 'morpholog.baseline'))
        = (attestation ->> 'mode' = 'migration')
    )
);

-- Keyset replay order: every audit read (the blessed tail, verify,
-- coverage, as-of) orders and pages by this pair.
CREATE INDEX audit_committed_at ON audit (committed_at, transition_id);

CREATE UNIQUE INDEX audit_one_activation ON audit (transformation_name)
    WHERE transformation_name = 'morpholog.activate';

CREATE INDEX audit_canonical ON audit (audit_order, act_ordinal, committed_at, transition_id);

-- The instant a row answers an as-of timestamp by, then the log order:
-- the resolver's one backward index step.
CREATE INDEX audit_instant ON audit ((coalesce(ordered_at, committed_at)), audit_order,
    act_ordinal, committed_at, transition_id);


-- Tamper-evident checkpoints over the audit log: a signed-tree-head
-- style commitment to a prefix of the log. Each checkpoint records the
-- RFC 6962 Merkle root of the first `tree_size` audit rows (in
-- (committed_at, transition_id) order). The prefix is bounded by the
-- audit resume watermark, so it is append-only-stable: no later writer
-- can insert inside an already-checkpointed prefix. The checkpoints
-- themselves form a hash chain (`checkpoint_hash` commits to the prior
-- one), so forging one historical root requires re-forging every later
-- checkpoint - and any externally-published root makes even that
-- detectable. The audit log stays untouched; leaves are recomputed.
CREATE TABLE audit_checkpoints (
    checkpoint_id         uuid         PRIMARY KEY,        -- UUIDv7
    -- Number of audit rows this checkpoint commits to (the RFC 6962
    -- tree size), counted in the canonical order, watermark-bounded. UNIQUE: one root per prefix length, so
    -- two checkpoint runs cannot record diverging roots at the same size.
    tree_size             bigint       NOT NULL UNIQUE CHECK (tree_size >= 0),
    -- The Merkle Tree Hash of those rows, rendered `sha256:<hex>`.
    root_hash             text         NOT NULL CHECK (root_hash ~ '^sha256:[0-9a-f]{64}$'),
    -- The prior checkpoint's `checkpoint_hash` (NULL for genesis). UNIQUE
    -- + the FK make the checkpoints a strict linked list: at most one
    -- child per parent, every parent real.
    prev_checkpoint_hash  text         UNIQUE REFERENCES audit_checkpoints (checkpoint_hash),
    -- SHA-256 over (tree_size, root_hash, prev_checkpoint_hash),
    -- rendered `sha256:<hex>` - this checkpoint's identity in the chain.
    checkpoint_hash       text         NOT NULL UNIQUE CHECK (checkpoint_hash ~ '^sha256:[0-9a-f]{64}$'),
    -- When the checkpoint was taken, and the last covered row's
    -- coordinates (NULL at tree_size 0). Diagnostic
    -- only - the root is the cryptographic commitment - but they make an
    -- operator's incident report legible.
    covered_until         timestamptz  NOT NULL,
    last_transition_id    uuid,
    last_committed_at     timestamptz,
    created_at            timestamptz  NOT NULL DEFAULT now(),
    -- Ed25519 signatures over this tree head; `[]` when unsigned. Each
    -- element is {key_id, purpose, public_key, signature}. Signing makes
    -- an externally held anchor attributable - tampering then needs the
    -- private key, not just write access (see `signing.rs`). The CHECK
    -- keeps a hand-edit from turning a tamper-evidence verdict into a
    -- decode error on the read path.
    signatures            jsonb        NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(signatures) = 'array'),
    -- External witnesses to this tree head; `[]` when none. Each element
    -- is {scheme, proof, submitted_to}: the authority's response stored
    -- as the exact bytes received (base64), and where it came from.
    -- Nothing derived is stored - the attested time and whether the
    -- proof verifies are read from the proof by the verifier, because
    -- witnesses sit outside checkpoint_hash and a stored derivation
    -- would be a mutable duplicate.
    witnesses             jsonb        NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(witnesses) = 'array')
);

-- At most one genesis checkpoint (the single chain root). A plain UNIQUE
-- on prev_checkpoint_hash permits many NULLs, so the single-genesis rule
-- needs its own partial index.
CREATE UNIQUE INDEX audit_checkpoints_one_genesis
    ON audit_checkpoints ((prev_checkpoint_hash IS NULL))
    WHERE prev_checkpoint_hash IS NULL;


-- Operational log of refused proposals. A rejection's transaction
-- rolls back, so its record is written AFTERWARDS in a separate
-- autocommit insert: at-most-once (a crash between rollback and
-- insert loses the record), and never inside the refusing
-- transaction. The audit table is the legitimacy-grade record;
-- this one answers the operational question "how often, and on
-- what grounds, did the rules refuse?" - the substrate for
-- coverage's `constrained` verdict.
CREATE TABLE rejections (
    rejection_id         uuid         PRIMARY KEY,        -- UUIDv7, app-generated
    transformation_name  text         NOT NULL,
    arguments            jsonb        NOT NULL CHECK (jsonb_typeof(arguments) = 'array'),
    -- Same codec as audit.actor: tagged EvalValue, v0 always a subject.
    actor                jsonb        NOT NULL,
    -- Which kind of rule refused: an invariant over the candidate
    -- state, a `require` gate, a `bind` with no candidates, or an
    -- `emit` that repeats an intent of the same act.
    kind                 text         NOT NULL CHECK (kind IN ('invariant', 'require', 'bind', 'emit')),
    -- The invariant's name for kind = 'invariant'. For a gate: its own
    -- name where the author gave it one, else the rendered expression.
    -- Structured at the source, never parsed back out of `reason`.
    rule                 text         NOT NULL,
    invariant_version    bigint,                          -- NULL for gate kinds
    reason               text         NOT NULL,           -- the exact envelope string
    -- The values the refused rule was reading, same codec as the
    -- envelope's witness. NULL when no bindings were captured (an
    -- invariant the kernel could not pin to one case, a gate refused
    -- before migration 024) and for every row written before this
    -- column existed. Diagnostic only: it inherits this table's at-most-once,
    -- operational standing, so it is a lead to follow and never proof of
    -- what a refusal saw.
    -- Non-empty or absent, never `[]`: absence means "nothing was
    -- captured", and an empty array would say "the rule was reading
    -- nothing", which is never true of a refusal.
    witness              jsonb                 CHECK (
                             witness IS NULL
                             OR (jsonb_typeof(witness) = 'array' AND jsonb_array_length(witness) > 0)
                         ),
    -- The comparison the refusal blamed, with its two values, same codec
    -- as the envelope's `compared`. NULL when it blamed none, could not
    -- evaluate it, or the row predates the column.
    compared             jsonb                 CHECK (
                             compared IS NULL OR jsonb_typeof(compared) = 'object'
                         ),
    -- A refused `or` whose branches are each a comparison: every
    -- branch's `compared`, in branch order. NULL otherwise, and then
    -- `compared` may say what was blamed; never `[]`.
    compared_branches    jsonb                 CHECK (
                             compared_branches IS NULL
                             OR (jsonb_typeof(compared_branches) = 'array'
                                 AND jsonb_array_length(compared_branches) > 0
                                 AND NOT jsonb_path_exists(compared_branches, '$[*] ? (@.type() != "object")'))
                         ),
    rejected_at          timestamptz  NOT NULL DEFAULT now(),
    -- The writer never emits a versioned gate or an unversioned
    -- invariant; the constraint keeps hand-edits from corrupting
    -- the operational evidence either way.
    CONSTRAINT rejections_kind_version_agree CHECK (
        (kind = 'invariant') = (invariant_version IS NOT NULL)
    ),
    -- One comparison blamed, or every branch of an `or`, never both.
    CONSTRAINT rejections_one_blame CHECK (compared IS NULL OR compared_branches IS NULL)
);

-- Keyset replay order for coverage, mirroring audit_committed_at.
CREATE INDEX rejections_rejected_at ON rejections (rejected_at, rejection_id);


-- Post-commit intents. Workers poll, deliver at-least-once,
-- update status. Duplicate delivery is the workers' problem
-- to tolerate via idempotency_key.
--
-- Delivery-state columns (failed_at, failure_reason, next_attempt_at,
-- compensation_transition_id, locked_by, lock_expires_at) are nullable;
-- they fill in as a row moves through the delivery state machine.
-- See docs/outbox-sketch.md for the sequencing.
CREATE TABLE outbox (
    intent_id                    uuid         PRIMARY KEY,
    transition_id                uuid         NOT NULL REFERENCES audit(transition_id),
    intent_type                  text         NOT NULL,
    arguments                    jsonb        NOT NULL CHECK (jsonb_typeof(arguments) = 'array'),
    idempotency_key              text         NOT NULL UNIQUE,
    status                       text         NOT NULL DEFAULT 'pending'
                                              CHECK (status IN (
                                                  'pending',
                                                  'in_progress',
                                                  'delivered',
                                                  'failed',
                                                  'compensation_in_progress',
                                                  'compensation_failed'
                                              )),
    attempt_count                int          NOT NULL DEFAULT 0,
    enqueued_at                  timestamptz  NOT NULL DEFAULT now(),
    last_attempt_at              timestamptz,
    delivered_at                 timestamptz,
    -- Delivery-state extensions (see docs/outbox-sketch.md).
    failed_at                    timestamptz,
    failure_reason               text,
    next_attempt_at              timestamptz,
    compensation_transition_id   uuid         REFERENCES audit(transition_id),
    locked_by                    text,
    lock_expires_at              timestamptz,
    -- How many times a worker leased the row for delivery (migration 040
    -- on). Not a count of attempts: a lease does not show the worker
    -- reached the receiver. Compensation leases are not counted.
    lease_count                  int          NOT NULL DEFAULT 0
);

-- Workers poll: oldest pending first. The `next_attempt_at`
-- column is also consulted at claim time so a row whose retry is
-- not yet due is skipped.
CREATE INDEX outbox_pending ON outbox (enqueued_at) WHERE status = 'pending';

-- Workers claim only rows whose `next_attempt_at` is due. This
-- index supports that filter cheaply for the pending+due case.
CREATE INDEX outbox_due_pending ON outbox (next_attempt_at)
    WHERE status = 'pending';

-- Supports earliest_pending_retry(intent_type), which the polling
-- worker calls after every idle drain to clamp its post-drain
-- sleep to the soonest scheduled retry. With multiple intent
-- types interleaved in the outbox, a single-column index on
-- next_attempt_at requires scanning past rows of other intent
-- types; the composite makes the lookup an index seek per intent
-- type instead.
CREATE INDEX outbox_pending_intent_next_attempt
    ON outbox (intent_type, next_attempt_at)
    WHERE status = 'pending';


-- The registry behind `morpholog provision indexes`. Two records, kept
-- apart: which partial expression indexes over `claims` Morpholog
-- manages (and so may delete), and which programmes require which
-- specification - whether Morpholog built the index or an operator's
-- equivalent one satisfies it. The indexes themselves are created by
-- the command from the specifications the SQL compiler emits; the
-- catalogue is the truth about what exists, and no correctness rests on
-- either table - the compiled checks are right without any index.
-- The positions a specification covers, in order: never empty, never
-- negative, none twice.
CREATE FUNCTION index_positions_valid(p integer[]) RETURNS boolean
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN cardinality(p) > 0
        AND array_ndims(p) = 1
        AND array_position(p, NULL) IS NULL
        AND 0 <= ALL (p)
        AND cardinality(p) = (SELECT count(DISTINCT x) FROM unnest(p) AS x);

CREATE TABLE managed_index (
    spec_digest        text        PRIMARY KEY,
    index_name         text        NOT NULL UNIQUE,
    predicate_name     text        NOT NULL,
    positions          integer[]   NOT NULL CHECK (index_positions_valid(positions)),
    representation     text        NOT NULL,
    expression_sql     text        NOT NULL,
    partial_predicate  text        NOT NULL,
    registered_at      timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE index_requirement (
    program_identity   text        NOT NULL,
    spec_digest        text        NOT NULL,
    program_hash       text        NOT NULL,
    reconciled_at      timestamptz NOT NULL DEFAULT now(),
    -- The argument positions the specification seeks on: what says whether
    -- a statistics object is still needed. Nullable for a binary from before
    -- they were recorded; resolved from the managed index of the same
    -- specification where one exists, otherwise unknown.
    positions          integer[]   CHECK (index_positions_valid(positions)),
    PRIMARY KEY (program_identity, spec_digest)
);

-- Kernel-computed read model (NOT governed state).
--
-- `morpholog_read` holds derived claims materialised by
-- `morpholog refresh derived`: the exact output of the kernel's
-- `enumerate_derived`, written so BI tools can read computed state in
-- plain SQL. These
-- rows are a discardable, refreshable PROJECTION, never evidence: the
-- proposal kernel, invariant evaluation, and value lookups never read
-- this schema. SQL is a projection of kernel-produced values, not a
-- second evaluator - the same principle as the base-predicate views,
-- whose interpreter-produced source is `morpholog.claims`.
--
-- The projection is GENERATION-based: a refresh builds a new generation
-- (its own `refresh_id`) without touching the live one, then flips a
-- single-row active pointer. Readers stay on the prior generation until
-- the flip commits, so a refresh never blocks or half-updates the read
-- surface, and the heavy bulk insert is decoupled from the instant
-- pointer swap.
CREATE SCHEMA IF NOT EXISTS morpholog_read;

-- `morpholog_read` is a discardable, separately-droppable cache, not
-- covered by `init`'s day-zero guard (which only checks `morpholog`), so
-- a lingering cache (e.g. after dropping only `morpholog`) is rebuilt
-- here rather than kept: kept, it would carry whatever shape it was
-- created with while the fresh record says every migration is applied.
--
-- One row per refresh generation (steady state: one, the active one).
-- Freshness is OPERATIONAL metadata: which model produced it, when, and
-- the latest audit transition VISIBLE in the refresh's read snapshot.
-- (Deliberately not modelled as governed claims - this is a read cache.)
--
-- `source_snapshot_*` is a coarse freshness marker, NOT a lossless
-- audit-resume high-water: `audit.committed_at` is the writer's
-- transaction-start time while row visibility follows commit order, so a
-- transaction still in flight when the snapshot is taken - whose
-- committed_at may sort EARLIER than this marker - is simply excluded and
-- picked up by the next refresh. A consumer wanting lossless resume reads
-- the audit log via `inspect audit`, not this column.
DROP TABLE IF EXISTS morpholog_read.derived_refreshes CASCADE;
CREATE TABLE morpholog_read.derived_refreshes (
    refresh_id      uuid        PRIMARY KEY,
    model_hash      text        NOT NULL,
    refreshed_at    timestamptz NOT NULL,
    source_snapshot_transition_id uuid,
    source_snapshot_committed_at  timestamptz,
    derived_claim_count bigint   NOT NULL
);

-- The single active generation. A refresh upserts this one row to flip
-- which generation readers and derived views see.
DROP TABLE IF EXISTS morpholog_read.derived_active CASCADE;
CREATE TABLE morpholog_read.derived_active (
    singleton  boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    refresh_id uuid    NOT NULL REFERENCES morpholog_read.derived_refreshes (refresh_id)
);

-- The materialised rows, partitioned by generation. `arguments` is the
-- kernel's positional value array, tagged-JSONB exactly as
-- `morpholog.claims.arguments` - so the exact computed value is preserved
-- and the (future) derived-view layer reuses the base-predicate
-- extractors unchanged. No key: the rows are the kernel's set-valued
-- output, already distinct, and keying on the whole argument array would
-- put the index row-size ceiling on a derived figure just as it once
-- did on a claim. The index leads with `refresh_id` so a derived view
-- filters by the active generation then predicate.
DROP TABLE IF EXISTS morpholog_read.derived_claims CASCADE;
CREATE TABLE morpholog_read.derived_claims (
    refresh_id     uuid  NOT NULL
                         REFERENCES morpholog_read.derived_refreshes (refresh_id)
                         ON DELETE CASCADE,
    predicate_name text  NOT NULL,
    arguments      jsonb NOT NULL CHECK (jsonb_typeof(arguments) = 'array')
);

CREATE INDEX derived_claims_generation_predicate
    ON morpholog_read.derived_claims (refresh_id, predicate_name);

-- Progress of a migration that prepares in steps before its own
-- transaction: one row per completed step. The runner reads it to resume
-- and deletes a migration's rows when it records the migration.
CREATE TABLE morpholog.migration_progress (
    version    int         NOT NULL,
    step       text        NOT NULL,
    detail     jsonb       NOT NULL DEFAULT '{}'::jsonb,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (version, step)
);

-- The admitted state at settled places in the audit log, so an as-of
-- read replays only the rows after the nearest one. A cache built from
-- the log on request, never written by a commit and never evidence: a
-- read that finds none, or one it cannot use, replays the whole log.
CREATE TABLE state_snapshots (
    snapshot_id    bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    -- The place in the log the state is as of, in the replay's order.
    audit_order    bigint      NOT NULL,
    act_ordinal    int         NOT NULL,
    committed_at   timestamptz NOT NULL,
    transition_id  uuid        NOT NULL,
    -- How the claims below encode the state; a read ignores any other.
    format         int         NOT NULL,
    claim_count    bigint      NOT NULL CHECK (claim_count >= 0),
    built_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (audit_order, act_ordinal, committed_at, transition_id, format)
);

-- One row per live claim, in the replay's order, with the transition
-- that admitted it while absent.
CREATE TABLE state_snapshot_claims (
    snapshot_id     bigint NOT NULL REFERENCES state_snapshots ON DELETE CASCADE,
    ordinal         bigint NOT NULL,
    predicate_name  text   NOT NULL,
    arguments       jsonb  NOT NULL CHECK (jsonb_typeof(arguments) = 'array'),
    asserted_in     uuid   NOT NULL,
    PRIMARY KEY (snapshot_id, ordinal)
);

-- The canonical audit order (migration 27).
CREATE SEQUENCE morpholog.audit_order_seq CACHE 1;
-- Microseconds since the epoch of the last `ordered_at` handed out.
CREATE SEQUENCE morpholog.audit_ordered_at_us CACHE 1 MINVALUE 0 START 0;

-- The order each open transaction drew, keyed by an id its caller cannot
-- choose. Rows of finished transactions are pruned as orders are drawn.
CREATE TABLE morpholog.audit_order_txn (
    xid         xid8        PRIMARY KEY,
    audit_order bigint      NOT NULL,
    next_act    int         NOT NULL,
    ordered_at  timestamptz NOT NULL
);
REVOKE ALL ON morpholog.audit_order_txn FROM PUBLIC;

-- The ordering lock G is the advisory session lock (625626, 0). An
-- order n is held as the transaction lock on the bigint (1 << 62) | n
-- until commit. Both keys are reserved.
--
-- Without its setting, PostgreSQL scans audit_order_txn once statistics
-- say it is tiny, and the scan conflicts with every other writer.
CREATE FUNCTION morpholog.audit_order_assign() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = morpholog, pg_temp
SET enable_seqscan = off AS $$
DECLARE
    -- This transaction's own row, found by its address: a search of the
    -- table would conflict, under serializable isolation, with every
    -- other writer's insert.
    held tid := nullif(current_setting('morpholog.audit_order_row', true), '')::tid;
    n bigint;
    us bigint;
BEGIN
    IF NEW.operations IS NULL THEN
        RAISE EXCEPTION 'this audit row records no operations: it was written by a binary older than the database'
            USING ERRCODE = '55000';
    END IF;
    IF held IS NOT NULL THEN
        UPDATE audit_order_txn SET next_act = next_act + 1
         WHERE ctid = held AND xid = pg_current_xact_id()
         RETURNING audit_order, next_act - 1, ordered_at, ctid
              INTO NEW.audit_order, NEW.act_ordinal, NEW.ordered_at, held;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'this transaction names an audit order that is not its own'
                USING ERRCODE = '55000';
        END IF;
    ELSE
        -- G is released on every path, a cancel included, so a pooled
        -- connection never keeps it.
        BEGIN
            PERFORM pg_advisory_lock(625626, 0);
            n := nextval('audit_order_seq');
            PERFORM pg_advisory_xact_lock((1::bigint << 62) | n);
            SELECT greatest(
                       floor(extract(epoch FROM clock_timestamp()) * 1000000)::bigint,
                       last_value + 1)
              INTO us FROM audit_ordered_at_us;
            PERFORM setval('audit_ordered_at_us', us);
            PERFORM pg_advisory_unlock(625626, 0);
        EXCEPTION WHEN OTHERS OR QUERY_CANCELED THEN
            PERFORM pg_advisory_unlock(625626, 0);
            RAISE;
        END;
        NEW.audit_order := n;
        NEW.act_ordinal := 0;
        NEW.ordered_at := timestamptz 'epoch' + us * interval '1 microsecond';
        INSERT INTO audit_order_txn VALUES (pg_current_xact_id(), n, 1, NEW.ordered_at)
            RETURNING ctid INTO held;
        -- Open and prepared transactions are at or above the snapshot's
        -- xmin, so only finished ones are removed.
        IF n % 64 = 0 THEN
            DELETE FROM audit_order_txn WHERE xid IN (
                SELECT xid FROM audit_order_txn
                 WHERE xid < pg_snapshot_xmin(pg_current_snapshot())
                 LIMIT 256);
        END IF;
    END IF;
    PERFORM set_config('morpholog.audit_order_row', held::text, true);
    -- The activation is order 1 alone: its baseline chunks at ordinals
    -- 0 to k-1, then its record at k. Each control row's ordinal is the
    -- number of chunks before it.
    IF NEW.transformation_name IN ('morpholog.activate', 'morpholog.baseline')
       AND (NEW.audit_order <> 1
            OR NEW.act_ordinal <> (SELECT count(*) FROM audit
                                    WHERE audit_order = 1
                                      AND transformation_name = 'morpholog.baseline')) THEN
        RAISE EXCEPTION 'the activation rows can only be the first order, chunks then record'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END $$;
REVOKE ALL ON FUNCTION morpholog.audit_order_assign() FROM PUBLIC;

CREATE TRIGGER audit_order BEFORE INSERT ON morpholog.audit
    FOR EACH ROW EXECUTE FUNCTION morpholog.audit_order_assign();

-- Every order below the result is final: committed or rolled back. It is
-- the least order still held, so a prepared transaction counts too, or
-- else the next order to be drawn.
CREATE FUNCTION morpholog.audit_watermark() RETURNS bigint
LANGUAGE plpgsql SECURITY DEFINER SET search_path = morpholog, pg_temp AS $$
DECLARE
    inflight bigint;
    last bigint;
    called boolean;
BEGIN
    BEGIN
        PERFORM pg_advisory_lock(625626, 0);
        SELECT min(((classid::bigint & 1073741823) << 32) | objid::bigint)
          INTO inflight FROM pg_catalog.pg_locks
         WHERE locktype = 'advisory'
           AND database = (SELECT oid FROM pg_catalog.pg_database
                            WHERE datname = current_database())
           AND objsubid = 1 AND classid::bigint BETWEEN 1073741824 AND 2147483647
           AND mode = 'ExclusiveLock' AND granted;
        SELECT last_value, is_called INTO last, called FROM audit_order_seq;
        PERFORM pg_advisory_unlock(625626, 0);
    EXCEPTION WHEN OTHERS OR QUERY_CANCELED THEN
        PERFORM pg_advisory_unlock(625626, 0);
        RAISE;
    END;
    RETURN coalesce(inflight, CASE WHEN called THEN last + 1 ELSE last END);
END $$;
REVOKE ALL ON FUNCTION morpholog.audit_watermark() FROM PUBLIC;

-- The watermark with the quiet case made final. When no order is held,
-- the ordering clock is moved up to the server clock, under G, and that
-- floor is returned: every order drawn later takes an instant above it
-- even if the clock steps back. The sequence never moves down, and
-- setval takes effect at once, so a cancelled call leaves only the
-- floor. It writes, so it runs outside a read-only transaction, on the
-- primary.
CREATE FUNCTION morpholog.audit_horizon(OUT audit_order bigint, OUT quiet_at timestamptz)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = morpholog, pg_temp AS $$
DECLARE
    inflight bigint;
    last bigint;
    called boolean;
    floor_us bigint;
BEGIN
    BEGIN
        PERFORM pg_advisory_lock(625626, 0);
        SELECT min(((classid::bigint & 1073741823) << 32) | objid::bigint)
          INTO inflight FROM pg_catalog.pg_locks
         WHERE locktype = 'advisory'
           AND database = (SELECT oid FROM pg_catalog.pg_database
                            WHERE datname = current_database())
           AND objsubid = 1 AND classid::bigint BETWEEN 1073741824 AND 2147483647
           AND mode = 'ExclusiveLock' AND granted;
        SELECT last_value, is_called INTO last, called FROM audit_order_seq;
        IF inflight IS NULL THEN
            SELECT greatest(last_value,
                            floor(extract(epoch FROM clock_timestamp()) * 1000000)::bigint)
              INTO floor_us FROM audit_ordered_at_us;
            PERFORM setval('audit_ordered_at_us', floor_us);
            quiet_at := timestamptz 'epoch' + floor_us * interval '1 microsecond';
        END IF;
        PERFORM pg_advisory_unlock(625626, 0);
    EXCEPTION WHEN OTHERS OR QUERY_CANCELED THEN
        PERFORM pg_advisory_unlock(625626, 0);
        RAISE;
    END;
    audit_order := coalesce(inflight, CASE WHEN called THEN last + 1 ELSE last END);
END $$;
REVOKE ALL ON FUNCTION morpholog.audit_horizon() FROM PUBLIC;

-- Claims carry no field names: a rule reads them by position. A programme
-- that gives a predicate other fields than its stored claims have misses
-- those claims, or reads one field as another, and says nothing. So the
-- database keeps what its claims' fields are, and which programmes were
-- checked against that, and records no commit by any other.
--
-- It says that a programme reads the claims as they were written. It does
-- not say that the state meets the programme's rules, or that anyone
-- authorised the programme to govern here.

-- The fields of each predicate a checked programme declares, in position
-- order: the kind as a stored value is tagged, and every name the
-- position has been declared under.
CREATE TABLE morpholog.claim_shape (
    predicate_name  text         PRIMARY KEY,
    fields          jsonb        NOT NULL CHECK (jsonb_typeof(fields) = 'array'),
    set_by          text         NOT NULL
);

CREATE TABLE morpholog.program_fit (
    model_hash      text         PRIMARY KEY CHECK (model_hash ~ '^sha256:[0-9a-f]{64}$'),
    -- The predicates it declares. Null for the programme of the last commit
    -- before this table existed, until it runs again and names them.
    declares        text[],
    -- `checked`: its declarations match. `in_force`: it committed here, so
    -- its declarations say what the claims' fields are. `declared`: an
    -- operator said so, and nothing here proves it.
    basis           text         NOT NULL CHECK (basis IN ('checked', 'in_force', 'declared')),
    fitted_at       timestamptz  NOT NULL DEFAULT now(),
    fitted_by       text         NOT NULL DEFAULT session_user,
    reason          text,
    -- Predicates whose claims other programmes admitted when this one named
    -- their fields, with the hashes of those programmes, null where none is
    -- recorded. What the fields meant to them is not known.
    unproven        jsonb,
    -- The programme that gave one of its predicates other fields.
    retired_by      text,
    retired_at      timestamptz,
    CHECK ((basis = 'declared') = (reason IS NOT NULL)),
    CHECK ((retired_by IS NULL) = (retired_at IS NULL))
);

-- Compare a programme's declarations with the claims, and record it if they
-- fit and `record` is set. Returns what does not fit; empty is a fit.
-- `declares` maps each predicate to its fields, [{"name", "kind"}, ...].
-- `baseline` lets it name the fields of claims nobody has named, which is
-- an operator's act; with a `reason`, also without having committed here.
CREATE FUNCTION morpholog.settle_program_fit(
    hash text, declares jsonb, record boolean, baseline boolean, reason text
) RETURNS jsonb
LANGUAGE plpgsql SET search_path = morpholog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
    mine       program_fit;
    in_force   text;
    may_name   boolean;
    p          record;
    known      jsonb;
    same_kinds boolean;
    fields_    jsonb;
    moved      jsonb;
    misfits    jsonb;
    others     jsonb;
    shapes     jsonb  := '{}';
    unproven   jsonb  := '{}';
    reshaped   text[] := '{}';
    problems   jsonb  := '[]';
BEGIN
    SELECT * INTO mine FROM program_fit f WHERE f.model_hash = hash;
    IF mine.declares IS NOT NULL AND mine.retired_by IS NULL THEN
        RETURN problems;
    END IF;
    IF mine.retired_by IS NOT NULL AND NOT baseline THEN
        RETURN jsonb_build_array(jsonb_build_object('problem', 'retired',
            'by', mine.retired_by, 'at', mine.retired_at));
    END IF;
    IF baseline AND reason IS NULL AND mine.model_hash IS NULL
       AND NOT EXISTS (SELECT 1 FROM audit a WHERE a.model_hash = hash) THEN
        RETURN jsonb_build_array(jsonb_build_object('problem', 'never_committed'));
    END IF;
    SELECT f.model_hash INTO in_force FROM program_fit f
     WHERE f.declares IS NULL AND f.retired_by IS NULL;
    IF in_force <> hash AND reason IS NULL THEN
        RETURN jsonb_build_array(jsonb_build_object('problem', 'fields_unknown',
            'in_force', in_force));
    END IF;
    may_name := baseline OR in_force IS NOT DISTINCT FROM hash;

    FOR p IN SELECT d.key AS name, d.value AS fields FROM jsonb_each(declares) d ORDER BY d.key
    LOOP
        known := (SELECT s.fields FROM claim_shape s WHERE s.predicate_name = p.name);
        same_kinds := jsonb_path_query_array(known, 'strict $[*].kind')
                    = jsonb_path_query_array(p.fields, 'strict $[*].kind');
        -- Each field with every name its position is known by.
        fields_ := (SELECT coalesce(jsonb_agg(jsonb_build_object(
                        'kind', f.v -> 'kind',
                        'names', CASE WHEN known -> (f.i::int - 1) -> 'names' ? (f.v ->> 'name')
                                      THEN known -> (f.i::int - 1) -> 'names'
                                      ELSE coalesce(known -> (f.i::int - 1) -> 'names', '[]')
                                           || jsonb_build_array(f.v ->> 'name') END)
                        ORDER BY f.i), '[]')
                      FROM jsonb_array_elements(p.fields) WITH ORDINALITY f(v, i));
        -- A name that belongs to another position and not to this one.
        moved := (SELECT jsonb_agg(m.found ORDER BY m.i) FROM (
                      SELECT DISTINCT ON (f.i) f.i, jsonb_build_object(
                                 'problem', 'field_moved', 'predicate', p.name,
                                 'field', f.v ->> 'name', 'from', k.i - 1, 'to', f.i - 1) AS found
                        FROM jsonb_array_elements(p.fields) WITH ORDINALITY f(v, i)
                        JOIN jsonb_array_elements(known) WITH ORDINALITY k(v, i)
                          ON k.i <> f.i AND k.v -> 'names' ? (f.v ->> 'name')
                       WHERE jsonb_array_length(known) = jsonb_array_length(p.fields)
                         AND NOT known -> (f.i::int - 1) -> 'names' ? (f.v ->> 'name')
                       ORDER BY f.i, k.i) m);
        IF same_kinds AND moved IS NULL THEN
            IF fields_ <> known THEN
                shapes := shapes || jsonb_build_object(p.name, fields_);
            END IF;
            CONTINUE;
        END IF;

        IF NOT EXISTS (SELECT 1 FROM claims c WHERE c.predicate_name = p.name) THEN
            -- Nothing to misread, so the fields are the programme's to set.
            shapes := shapes || jsonb_build_object(p.name,
                (SELECT coalesce(jsonb_agg(jsonb_build_object('kind', f.v -> 'kind',
                            'names', jsonb_build_array(f.v ->> 'name')) ORDER BY f.i), '[]')
                   FROM jsonb_array_elements(p.fields) WITH ORDINALITY f(v, i)));
            IF known IS NOT NULL THEN
                reshaped := reshaped || p.name;
            END IF;
            CONTINUE;
        END IF;

        IF known IS NULL THEN
            -- Who admitted them: a claim whose transition the record does
            -- not hold, or holds without a hash, counts as unknown.
            others := (SELECT coalesce(jsonb_agg(DISTINCT a.model_hash)
                                       FILTER (WHERE a.model_hash IS DISTINCT FROM hash), '[]')
                         FROM claims c LEFT JOIN audit a ON a.transition_id = c.asserted_in
                        WHERE c.predicate_name = p.name);
            IF NOT may_name THEN
                problems := problems || jsonb_build_object('problem', 'fields_unknown',
                    'predicate', p.name, 'admitted_by', others);
                CONTINUE;
            END IF;
            IF others <> '[]' THEN
                unproven := unproven || jsonb_build_object(p.name, others);
            END IF;
        END IF;
        problems := problems || coalesce(moved, '[]');
        IF same_kinds THEN
            CONTINUE;
        END IF;
        misfits := (SELECT jsonb_agg(jsonb_build_object('problem', 'stored_shape',
                               'predicate', p.name, 'kinds', s.shape, 'claims', s.claims)
                               ORDER BY s.shape)
                      FROM (SELECT x.shape, count(*) AS claims
                              FROM (SELECT coalesce((
                                        SELECT jsonb_agg(jsonb_build_array(e.v ->> 'type',
                                                             e.v -> 'value' ->> 'unit')
                                                         ORDER BY e.i)
                                          FROM jsonb_array_elements(c.arguments)
                                               WITH ORDINALITY e(v, i)), '[]') AS shape
                                      FROM claims c WHERE c.predicate_name = p.name) x
                             GROUP BY x.shape) s
                     WHERE jsonb_array_length(s.shape) <> jsonb_array_length(p.fields)
                        OR EXISTS (SELECT 1 FROM jsonb_array_elements(p.fields)
                                                  WITH ORDINALITY f(v, i)
                                    WHERE f.v -> 'kind' ->> 0 <> 'any'
                                      AND f.v -> 'kind' <> s.shape -> (f.i::int - 1)));
        IF misfits IS NOT NULL THEN
            problems := problems || misfits;
        ELSE
            shapes := shapes || jsonb_build_object(p.name, fields_);
            -- Every claim fits a kind wider or narrower than the known one,
            -- but the programmes that declared that one no longer do.
            IF known IS NOT NULL THEN
                reshaped := reshaped || p.name;
            END IF;
        END IF;
    END LOOP;

    IF problems <> '[]' OR NOT record THEN
        RETURN problems;
    END IF;
    INSERT INTO claim_shape (predicate_name, fields, set_by)
    SELECT s.key, s.value, hash FROM jsonb_each(shapes) s
        ON CONFLICT (predicate_name) DO UPDATE
       SET fields = excluded.fields, set_by = excluded.set_by;
    UPDATE program_fit f SET retired_by = hash, retired_at = now()
     WHERE f.model_hash <> hash AND f.retired_by IS NULL
       AND (f.declares && reshaped OR f.declares IS NULL);
    INSERT INTO program_fit (model_hash, declares, basis, reason, unproven)
    VALUES (hash, ARRAY(SELECT d.key FROM jsonb_each(declares) d ORDER BY d.key),
            CASE WHEN reason IS NOT NULL THEN 'declared'
                 WHEN may_name THEN 'in_force' ELSE 'checked' END,
            reason, nullif(unproven, '{}'))
        ON CONFLICT (model_hash) DO UPDATE
       SET declares = excluded.declares, basis = excluded.basis,
           fitted_at = excluded.fitted_at, fitted_by = excluded.fitted_by,
           reason = excluded.reason, unproven = excluded.unproven,
           retired_by = NULL, retired_at = NULL;
    RETURN problems;
END $$;
REVOKE ALL ON FUNCTION morpholog.settle_program_fit(text, jsonb, boolean, boolean, text)
    FROM PUBLIC;

-- What a writer may ask: it states its declarations, and the comparison
-- decides. It can neither name the fields of claims it did not write nor
-- write these tables.
CREATE FUNCTION morpholog.fit_program(hash text, declares jsonb) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER SET search_path = morpholog, pg_temp
    AS $$ SELECT settle_program_fit(hash, declares, true, false, NULL) $$;
REVOKE ALL ON FUNCTION morpholog.fit_program(text, jsonb) FROM PUBLIC;

-- The same question, recording nothing.
CREATE FUNCTION morpholog.program_misfits(hash text, declares jsonb) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER SET search_path = morpholog, pg_temp
    AS $$ SELECT settle_program_fit(hash, declares, false, false, NULL) $$;
REVOKE ALL ON FUNCTION morpholog.program_misfits(text, jsonb) FROM PUBLIC;

-- Every route to a commit writes an audit row, a process started before
-- this table included. The read is part of the writer's transaction, so a
-- programme retired while it runs cannot commit either.
CREATE FUNCTION morpholog.audit_program_fits() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = morpholog, pg_temp
SET enable_seqscan = off AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM program_fit f
                    WHERE f.model_hash = NEW.model_hash AND f.retired_by IS NULL) THEN
        RAISE EXCEPTION 'programme % has not been checked against the claims this database holds, so nothing was committed',
            coalesce(NEW.model_hash, 'without a hash')
            USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END $$;
REVOKE ALL ON FUNCTION morpholog.audit_program_fits() FROM PUBLIC;

CREATE TRIGGER audit_program_fits BEFORE INSERT ON morpholog.audit
    FOR EACH ROW EXECUTE FUNCTION morpholog.audit_program_fits();

-- The ledger of the v0.0.14 schema this file embodies, so that a v0.0.14
-- binary reads a fresh database as current too. The newest row is the
-- baseline this binary starts from; a test holds it there.
INSERT INTO schema_migrations (version, name) VALUES
    (1, 'outbox_delivery_state'),
    (2, 'compensation_in_progress'),
    (3, 'outbox_intent_type_next_attempt_index'),
    (4, 'audit_actor'),
    (5, 'rejections'),
    (6, 'audit_keyset_index'),
    (7, 'derived_read_cache'),
    (8, 'checkpoint_signatures'),
    (9, 'audit_attestation'),
    (10, 'rejections_witness'),
    (11, 'schema_migrations'),
    (12, 'claims_hash_key'),
    (13, 'checkpoint_witnesses'),
    (14, 'audit_parameters'),
    (15, 'managed_indexes'),
    (16, 'timestamp_nanos'),
    (17, 'value_key_v1'),
    (18, 'date_ordinal'),
    (19, 'requirement_position'),
    (20, 'audit_model_hash'),
    (21, 'audit_semantics_version'),
    (22, 'audit_drawn_subjects'),
    (23, 'deployment_roles'),
    (24, 'gate_witness'),
    (25, 'rejection_compared'),
    (26, 'decimal_arithmetic'),
    (27, 'canonical_order'),
    (28, 'exact_arithmetic'),
    (29, 'executor_role'),
    (30, 'state_snapshots'),
    (31, 'deployment_identity'),
    (32, 'rejection_compared_branches'),
    (33, 'index_positions'),
    (34, 'exact_fractions'),
    (35, 'timestamp_nanos_calendar'),
    (36, 'function_bodies'),
    (37, 'repeated_intent_refusals'),
    (38, 'claim_key'),
    (39, 'date_ordinal_quick_path'),
    (40, 'outbox_lease_count'),
    (41, 'audit_order_plan'),
    (42, 'program_fit');
