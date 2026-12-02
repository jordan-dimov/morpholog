-- Exact fractions for live views: a number is ARRAY[numerator,
-- denominator]::numeric[], reduced, the denominator positive, NULL where
-- the kernel errs (a zero divisor, past the 4096-bit budget, a value no
-- decimal holds where one is kept). Integer arithmetic only.
--
-- Division is exact from semantics version 9, so `decimal_div_v1`, which
-- rounded a quotient to 28 places, is retired: a live view generated
-- before calls it, and now fails naming the fix rather than keep the old
-- answer. The compiled checks no longer call it.
--
-- Idempotent: each function is created only where absent, and an
-- existing one must be exactly this one, marker and body, or the
-- migration refuses to touch it.

DO $migration$
DECLARE
    f record;
    marker text;
    body_digest text;
BEGIN
    PERFORM set_config('search_path', 'pg_catalog', true);
    FOR f IN
        SELECT * FROM (VALUES
        (0, 'morpholog.rat_norm_v1(numeric, numeric)', 'morpholog rat norm v1',
         '6870cbd5b9f3bc71985c795bcb76283c3bb0a8e0c83192be0cc595cd66b30a4c',
         $create$CREATE FUNCTION morpholog.rat_norm_v1(n numeric, d numeric) RETURNS numeric[]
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
$$;$create$),
        (1, 'morpholog.rat_v1(numeric)', 'morpholog rat v1',
         'b976f94b2bca291240c8cbdb58294768d58470e646e7b748b2c6e78fa0ff3ea2',
         $create$CREATE FUNCTION morpholog.rat_v1(x numeric) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(x * (10::numeric ^ scale(x)), 10::numeric ^ scale(x))
$$;$create$),
        (2, 'morpholog.dec_budget_v1(numeric)', 'morpholog dec budget v1',
         '5b371fd5069b7d115810cd0e81ceb3e989c6d6423fbeb7a54b62da2995cb2b82',
         $create$CREATE FUNCTION morpholog.dec_budget_v1(x numeric) RETURNS numeric
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN abs(x) < 1e600 AND scale(x) <= 600 THEN x
        WHEN morpholog.rat_v1(x) IS NOT NULL THEN x
    END
$$;$create$),
        (3, 'morpholog.rat_add_v1(numeric[], numeric[])', 'morpholog rat add v1',
         'd052567b54fe5169d9691a448be253cad7463354d6e7fa2867595c3bd44b9b07',
         $create$CREATE FUNCTION morpholog.rat_add_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[2] + b[1] * a[2], a[2] * b[2])
$$;$create$),
        (4, 'morpholog.rat_sub_v1(numeric[], numeric[])', 'morpholog rat sub v1',
         '57c2f63cab010da19911f98978fbfa4d9e25c11621c0a03180482afc7010af21',
         $create$CREATE FUNCTION morpholog.rat_sub_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[2] - b[1] * a[2], a[2] * b[2])
$$;$create$),
        (5, 'morpholog.rat_mul_v1(numeric[], numeric[])', 'morpholog rat mul v1',
         'b6820d507ad558a51201102282cf5555caef5bdb9c41006ba246db08fb07b551',
         $create$CREATE FUNCTION morpholog.rat_mul_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[1], a[2] * b[2])
$$;$create$),
        (6, 'morpholog.rat_div_v1(numeric[], numeric[])', 'morpholog rat div v1',
         '0267a0bae1064bc6c0b23f0c5246f02c6167af8dfa51c4fb636d6f8cab563355',
         $create$CREATE FUNCTION morpholog.rat_div_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT morpholog.rat_norm_v1(a[1] * b[2], a[2] * b[1])
$$;$create$),
        (7, 'morpholog.rat_rem_v1(numeric[], numeric[])', 'morpholog rat rem v1',
         '90b2693d7f9a3f279280fee51b265978446fb2197f31f39dd9c0875d32ac3331',
         $create$CREATE FUNCTION morpholog.rat_rem_v1(a numeric[], b numeric[]) RETURNS numeric[]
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
$$;$create$),
        (8, 'morpholog.rat_cmp_v1(numeric[], numeric[])', 'morpholog rat cmp v1',
         'f7314170b88a2715151f94f4edc0f81f6a0616a816a1338e9217b16ab2b5ab89',
         $create$CREATE FUNCTION morpholog.rat_cmp_v1(a numeric[], b numeric[]) RETURNS integer
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT sign(a[1] * b[2] - b[1] * a[2])::integer
$$;$create$),
        (9, 'morpholog.rat_abs_v1(numeric[])', 'morpholog rat abs v1',
         '898fb5d47bace3dc8b1404132cba908f1b399c4738da9af3230b734593a18be5',
         $create$CREATE FUNCTION morpholog.rat_abs_v1(a numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT ARRAY[abs(a[1]), a[2]]
$$;$create$),
        (10, 'morpholog.rat_min_v1(numeric[], numeric[])', 'morpholog rat min v1',
         '38c01f6c16a89c991c50411cd424da252e96038509f266fbdaaa02ad1da9baee',
         $create$CREATE FUNCTION morpholog.rat_min_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT CASE WHEN morpholog.rat_cmp_v1(a, b) <= 0 THEN a ELSE b END
$$;$create$),
        (11, 'morpholog.rat_max_v1(numeric[], numeric[])', 'morpholog rat max v1',
         '19f736c9d57f94fd015169de12bb7b4f926c889ee6ff9c4762ca957ddcf2c0bf',
         $create$CREATE FUNCTION morpholog.rat_max_v1(a numeric[], b numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT CASE WHEN morpholog.rat_cmp_v1(a, b) >= 0 THEN a ELSE b END
$$;$create$),
        (12, 'morpholog.rat_round_v1(numeric[], numeric[])', 'morpholog rat round v1',
         '995c54e68338a71e9666aa21ab66ab9e7856b5da7ec152dced5b1d3efc04977a',
         $create$CREATE FUNCTION morpholog.rat_round_v1(a numeric[], q numeric[]) RETURNS numeric[]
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
$$;$create$),
        (13, 'morpholog.rat_decimal_v1(numeric[])', 'morpholog rat decimal v1',
         'cdd756b1e63baceb2c482788cc6e7bb376bb4649aa765fae9ab7cbcf0abdce10',
         $create$CREATE FUNCTION morpholog.rat_decimal_v1(a numeric[]) RETURNS numeric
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
$$;$create$),
        (14, 'morpholog.rat_tagged_v1(numeric[], text)', 'morpholog rat tagged v1',
         '25fedaed68f1655fa58c4adc044995a006a378330a10427cae0ee1880c80aba1',
         $create$CREATE FUNCTION morpholog.rat_tagged_v1(a numeric[], u text) RETURNS jsonb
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
$$;$create$),
        (15, 'morpholog.rat_sum_step_v1(numeric[], numeric[])', 'morpholog rat sum step v1',
         '3ba211ff732c9b28ea13707a77a758e567045f9414f03fe098b9e88bf0b3bc00',
         $create$CREATE FUNCTION morpholog.rat_sum_step_v1(state numeric[], term numeric[]) RETURNS numeric[]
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
$$;$create$),
        (16, 'morpholog.rat_sum_final_v1(numeric[])', 'morpholog rat sum final v1',
         '223baa024dba23718cdf119046bb855d3c211aa7b684d3e8fa29a95cf71fcabc',
         $create$CREATE FUNCTION morpholog.rat_sum_final_v1(state numeric[]) RETURNS numeric[]
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
AS $$
    SELECT CASE WHEN state IS NULL THEN NULL ELSE morpholog.rat_norm_v1(state[1], state[2]) END
$$;$create$)
        ) AS t(position, signature, marker, digest, definition)
        ORDER BY position
    LOOP
        IF to_regprocedure(f.signature) IS NULL THEN
            EXECUTE f.definition;
            EXECUTE format('COMMENT ON FUNCTION %s IS %L', f.signature, f.marker);
        ELSE
            SELECT obj_description(oid, 'pg_proc'), encode(sha256(convert_to(prosrc, 'UTF8')), 'hex')
              INTO marker, body_digest
              FROM pg_proc
             WHERE oid = f.signature::regprocedure;
            IF marker IS DISTINCT FROM f.marker OR body_digest IS DISTINCT FROM f.digest THEN
                RAISE EXCEPTION '% exists and is not the one migration 034 defines (marker %, body %); refusing to replace it', f.signature, coalesce(marker, 'none'), body_digest;
            END IF;
        END IF;
    END LOOP;

    IF to_regprocedure('morpholog.rat_sum_v1(numeric[])') IS NULL THEN
        CREATE AGGREGATE morpholog.rat_sum_v1(numeric[]) (
            SFUNC = morpholog.rat_sum_step_v1,
            STYPE = numeric[],
            FINALFUNC = morpholog.rat_sum_final_v1,
            INITCOND = '{0,1}'
        );
        COMMENT ON AGGREGATE morpholog.rat_sum_v1(numeric[]) IS 'morpholog rat sum v1';
    ELSIF NOT EXISTS (
        SELECT 1 FROM pg_aggregate a
         WHERE a.aggfnoid = 'morpholog.rat_sum_v1(numeric[])'::regprocedure
           AND a.aggtransfn = 'morpholog.rat_sum_step_v1(numeric[], numeric[])'::regprocedure
           AND a.aggfinalfn = 'morpholog.rat_sum_final_v1(numeric[])'::regprocedure
           AND a.agginitval = '{0,1}'
           AND obj_description(a.aggfnoid, 'pg_proc') = 'morpholog rat sum v1'
    ) THEN
        RAISE EXCEPTION 'morpholog.rat_sum_v1 exists and is not the one migration 034 defines; refusing to replace it';
    END IF;

    SELECT obj_description(oid, 'pg_proc'), encode(sha256(convert_to(prosrc, 'UTF8')), 'hex')
      INTO marker, body_digest
      FROM pg_proc
     WHERE oid = 'morpholog.decimal_div_v1(numeric, numeric)'::regprocedure;
    IF marker = 'morpholog decimal division v1' AND body_digest = 'fae7f1085eb957c13df8baffbfafbda55b27099e8a765b353cbe25c5172e5421' THEN
        CREATE OR REPLACE FUNCTION morpholog.decimal_div_v1(a numeric, b numeric) RETURNS numeric
            LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
        AS $$
BEGIN
    RAISE EXCEPTION 'a view generated before semantics version 9 divides here, rounding a quotient to 28 places; regenerate it with `morpholog generate views` and apply it again';
END
$$;
        COMMENT ON FUNCTION morpholog.decimal_div_v1(numeric, numeric) IS 'morpholog decimal division v1 retired';
    ELSIF marker IS DISTINCT FROM 'morpholog decimal division v1 retired'
       OR body_digest IS DISTINCT FROM '8c425e5ee8170fa33e2b4f841cafe19803a818f2a859b1aa5705d605834da14c' THEN
        RAISE EXCEPTION 'morpholog.decimal_div_v1 is neither the one migration 026 defines nor the one migration 034 retires (marker %, body %); refusing to replace it', coalesce(marker, 'none'), body_digest;
    END IF;
END
$migration$;
