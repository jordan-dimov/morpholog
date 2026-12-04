-- The same coordinate for every stored timestamp, from PostgreSQL's own
-- calendar rather than arithmetic by hand. Views keep calling it by its
-- identity, so none is regenerated, and no index is built on it.

CREATE OR REPLACE FUNCTION morpholog.timestamp_nanos(v jsonb) RETURNS numeric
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
