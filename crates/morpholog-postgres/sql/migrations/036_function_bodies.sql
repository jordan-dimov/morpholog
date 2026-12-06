-- Function bodies a reader's query and a plan no longer re-parse.
--
-- A live view's functions no longer name this schema in a body resolved
-- as the caller. A string body was parsed again as the view's reader,
-- and so was a PL/pgSQL body naming this schema, so a reader granted
-- only the views was refused (#974). Most get SQL-standard bodies, bound
-- when created. rat_rem_v1 and rat_round_v1 are PL/pgSQL, faster in a
-- view, and reduce their result without calling rat_norm_v1.
-- value_key_v1 stays PL/pgSQL and walks a collection without calling
-- itself by name. Every key is the one it gave before, so no
-- expression index over it changes.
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

CREATE OR REPLACE FUNCTION morpholog.rat_min_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN morpholog.rat_cmp_v1(a, b) <= 0 THEN a ELSE b END;

CREATE OR REPLACE FUNCTION morpholog.rat_max_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN CASE WHEN morpholog.rat_cmp_v1(a, b) >= 0 THEN a ELSE b END;

CREATE OR REPLACE FUNCTION morpholog.rat_round_v1(a numeric[], q numeric[]) RETURNS numeric[]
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

CREATE OR REPLACE FUNCTION morpholog.value_key_v1(v jsonb) RETURNS jsonb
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
