-- Function bodies a reader's query and a plan no longer re-parse.
--
-- The functions a live view calls that call this schema's own get
-- SQL-standard bodies, bound when created. A string body was parsed
-- again as the view's reader, and so was a PL/pgSQL body naming this
-- schema, so a reader granted only the views was refused (#974).
--
-- claim_digest becomes PL/pgSQL. The planner could never inline it, and
-- PostgreSQL 19 retried for every index on every plan (bug #19936). Its
-- result is the same bytes, so no index or stored digest changes.
--
-- CREATE OR REPLACE keeps each function's identity, owner, grants and
-- marker, so views, indexes and the generated column still use them.

CREATE OR REPLACE FUNCTION morpholog.claim_digest(args jsonb) RETURNS bytea
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    RETURN pg_catalog.sha256(pg_catalog.convert_to(args::text, 'UTF8'));
END
$$;

CREATE OR REPLACE FUNCTION morpholog.rat_v1(x numeric) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(x * (10::numeric ^ scale(x)), 10::numeric ^ scale(x));

CREATE OR REPLACE FUNCTION morpholog.dec_budget_v1(x numeric) RETURNS numeric
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE
        WHEN abs(x) < 1e600 AND scale(x) <= 600 THEN x
        WHEN morpholog.rat_v1(x) IS NOT NULL THEN x
    END;

CREATE OR REPLACE FUNCTION morpholog.rat_add_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[2] + b[1] * a[2], a[2] * b[2]);

CREATE OR REPLACE FUNCTION morpholog.rat_sub_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[2] - b[1] * a[2], a[2] * b[2]);

CREATE OR REPLACE FUNCTION morpholog.rat_mul_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[1], a[2] * b[2]);

CREATE OR REPLACE FUNCTION morpholog.rat_div_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN morpholog.rat_norm_v1(a[1] * b[2], a[2] * b[1]);

CREATE OR REPLACE FUNCTION morpholog.rat_rem_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN b[1] = 0 THEN NULL
        ELSE morpholog.rat_norm_v1(a[1] * b[2] - div(a[1] * b[2], a[2] * b[1]) * b[1] * a[2], a[2] * b[2])
    END;

CREATE OR REPLACE FUNCTION morpholog.rat_min_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN morpholog.rat_cmp_v1(a, b) <= 0 THEN a ELSE b END;

CREATE OR REPLACE FUNCTION morpholog.rat_max_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN morpholog.rat_cmp_v1(a, b) >= 0 THEN a ELSE b END;

CREATE OR REPLACE FUNCTION morpholog.rat_round_v1(a numeric[], q numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN q[1] <= 0 THEN NULL
        ELSE morpholog.rat_norm_v1(
            (div(a[1] * q[2], a[2] * q[1])
             + CASE WHEN 2 * abs(a[1] * q[2] - div(a[1] * q[2], a[2] * q[1]) * (a[2] * q[1])) >= a[2] * q[1]
                    THEN sign(a[1] * q[2]) ELSE 0 END) * q[1],
            q[2])
    END;

CREATE OR REPLACE FUNCTION morpholog.rat_tagged_v1(a numeric[], u text) RETURNS jsonb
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

CREATE OR REPLACE FUNCTION morpholog.rat_sum_final_v1(state numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE WHEN state IS NULL THEN NULL ELSE morpholog.rat_norm_v1(state[1], state[2]) END;
