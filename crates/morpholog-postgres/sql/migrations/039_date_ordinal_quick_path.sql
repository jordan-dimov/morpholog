-- The coordinate dates are compared by, without a regular expression for
-- an ordinary date. Every answer and every error is the one it gave
-- before, so no decision changes. CREATE OR REPLACE keeps the function's
-- identity, owner, grants and marker.

CREATE OR REPLACE FUNCTION morpholog.date_ordinal(v jsonb) RETURNS integer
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
