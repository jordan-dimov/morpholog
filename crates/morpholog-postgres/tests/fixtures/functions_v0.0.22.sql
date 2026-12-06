-- The functions migration 036 replaces, as v0.0.22 defined them
-- (`git show v0.0.22:crates/morpholog-core/sql/schema.sql`): where a
-- deployment stands before it.

CREATE OR REPLACE FUNCTION morpholog.claim_digest(args jsonb) RETURNS bytea
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN sha256(convert_to(args::text, 'UTF8'));

CREATE OR REPLACE FUNCTION morpholog.rat_v1(x numeric) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(x * (10::numeric ^ scale(x)), 10::numeric ^ scale(x))
$$;

CREATE OR REPLACE FUNCTION morpholog.dec_budget_v1(x numeric) RETURNS numeric
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN abs(x) < 1e600 AND scale(x) <= 600 THEN x
        WHEN morpholog.rat_v1(x) IS NOT NULL THEN x
    END
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_add_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[2] + b[1] * a[2], a[2] * b[2])
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_sub_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[2] - b[1] * a[2], a[2] * b[2])
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_mul_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[1], a[2] * b[2])
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_div_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[2], a[2] * b[1])
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_rem_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    q numeric;
BEGIN
    IF b[1] = 0 THEN
        RETURN NULL;
    END IF;
    q := div(a[1] * b[2], a[2] * b[1]);
    RETURN morpholog.rat_norm_v1(a[1] * b[2] - q * b[1] * a[2], a[2] * b[2]);
END
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_min_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT CASE WHEN morpholog.rat_cmp_v1(a, b) <= 0 THEN a ELSE b END
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_max_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT CASE WHEN morpholog.rat_cmp_v1(a, b) >= 0 THEN a ELSE b END
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_round_v1(a numeric[], q numeric[]) RETURNS numeric[]
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    rn numeric := a[1] * q[2];
    rd numeric := a[2] * q[1];
    k numeric;
    rest numeric;
    result numeric[];
BEGIN
    IF q[1] <= 0 THEN
        RETURN NULL;
    END IF;
    k := div(rn, rd);
    rest := rn - k * rd;
    IF 2 * abs(rest) >= rd THEN
        k := k + sign(rn);
    END IF;
    RETURN morpholog.rat_norm_v1(k * q[1], q[2]);
END
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_tagged_v1(a numeric[], u text) RETURNS jsonb
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN a IS NULL THEN NULL::jsonb
        WHEN morpholog.rat_decimal_v1(a) IS NOT NULL AND u IS NULL THEN
            jsonb_build_object('type', 'decimal', 'value', trim_scale(morpholog.rat_decimal_v1(a))::text)
        WHEN morpholog.rat_decimal_v1(a) IS NOT NULL THEN
            jsonb_build_object('type', 'quantity', 'value', jsonb_build_object('amount', trim_scale(morpholog.rat_decimal_v1(a))::text, 'unit', u))
        WHEN u IS NULL THEN
            jsonb_build_object('type', 'fraction', 'value', jsonb_build_object('numerator', trim_scale(a[1])::text, 'denominator', trim_scale(a[2])::text))
        ELSE
            jsonb_build_object('type', 'fraction', 'value', jsonb_build_object('numerator', trim_scale(a[1])::text, 'denominator', trim_scale(a[2])::text, 'unit', u))
    END
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_sum_final_v1(state numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
AS $$
    SELECT CASE WHEN state IS NULL THEN NULL ELSE morpholog.rat_norm_v1(state[1], state[2]) END
$$;

CREATE OR REPLACE FUNCTION morpholog.value_key_v1(v jsonb) RETURNS jsonb
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
DECLARE
    tag text;
    elements jsonb;
BEGIN
    IF jsonb_typeof(v) <> 'object' THEN
        RETURN jsonb_build_array('raw', v);
    END IF;
    tag := v ->> 'type';
    IF tag IS NULL THEN
        RETURN jsonb_build_array('raw', v);
    END IF;
    CASE tag
        WHEN 'decimal' THEN
            RETURN jsonb_build_array(tag, trim_scale((v ->> 'value')::numeric)::text);
        WHEN 'quantity' THEN
            RETURN jsonb_build_array(tag, v -> 'value' ->> 'unit', trim_scale((v -> 'value' ->> 'amount')::numeric)::text);
        WHEN 'collection' THEN
            SELECT coalesce(jsonb_agg(morpholog.value_key_v1(element) ORDER BY ordinal), '[]'::jsonb)
              INTO elements
              FROM jsonb_array_elements(v -> 'value') WITH ORDINALITY AS items(element, ordinal);
            RETURN jsonb_build_array(tag, elements);
        ELSE
            RETURN jsonb_build_array(tag, v -> 'value');
    END CASE;
END
$$;
