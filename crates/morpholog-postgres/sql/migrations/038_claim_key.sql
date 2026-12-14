-- A claim is keyed by value. The key was a digest of the arguments as they
-- were written, so a figure written `1` in one act and `1.0` in another
-- made two rows of one claim (#995), and a rule checked in SQL counted it
-- twice. Before this script runs, the same transaction has merged every
-- claim the table held twice, against a replay of the log.
--
-- The new expression rewrites the table and rebuilds its key.

CREATE FUNCTION morpholog.claim_key_v1(args jsonb) RETURNS bytea
    LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE
AS $$
BEGIN
    RETURN morpholog.claim_digest(morpholog.value_key_v1(
        pg_catalog.jsonb_build_object('type', 'collection', 'value', args)));
END
$$;
COMMENT ON FUNCTION morpholog.claim_key_v1(jsonb) IS 'morpholog claim key v1';

ALTER TABLE morpholog.claims
    ALTER COLUMN arguments_hash SET EXPRESSION AS (morpholog.claim_key_v1(arguments));
