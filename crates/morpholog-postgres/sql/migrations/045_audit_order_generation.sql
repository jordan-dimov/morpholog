-- A database restored from a dump on another server could refuse acts. The
-- table below is keyed by transaction id, which belongs to one server, and
-- a dump carries the rows of transactions already finished. Each act whose
-- id met a leftover row was refused.
--
-- A dump does not copy a materialised view: the restore computes it, after
-- the table's rows. The view below therefore gives a generation above that
-- of every restored row, and the key now holds the generation.
--
-- The lock waits for every open and prepared transaction, so no row still
-- in use is removed.
LOCK TABLE morpholog.audit_order_txn IN ACCESS EXCLUSIVE MODE;
DELETE FROM morpholog.audit_order_txn;
ALTER TABLE morpholog.audit_order_txn
    ADD COLUMN generation bigint NOT NULL,
    DROP CONSTRAINT audit_order_txn_pkey,
    ADD PRIMARY KEY (generation, xid);

CREATE MATERIALIZED VIEW morpholog.audit_order_generation AS
    SELECT coalesce(max(generation), 0) + 1 AS generation
      FROM morpholog.audit_order_txn;
REVOKE ALL ON morpholog.audit_order_generation FROM PUBLIC;
-- The trigger below keeps its owner, so the view it reads takes that owner
-- too: a superuser who is not the schema's owner may be running this.
DO $$ BEGIN
    EXECUTE format('ALTER MATERIALIZED VIEW morpholog.audit_order_generation OWNER TO %s',
                   (SELECT proowner::regrole FROM pg_proc
                     WHERE oid = 'morpholog.audit_order_assign()'::regprocedure));
END $$;

CREATE OR REPLACE FUNCTION morpholog.audit_order_assign() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = morpholog, pg_temp
SET enable_seqscan = off AS $$
DECLARE
    -- This transaction's own row, found by its address: a search of the
    -- table would conflict, under serializable isolation, with every
    -- other writer's insert.
    held tid := nullif(current_setting('morpholog.audit_order_row', true), '')::tid;
    n bigint;
    g bigint := (SELECT generation FROM audit_order_generation);
    us bigint;
BEGIN
    IF NEW.operations IS NULL THEN
        RAISE EXCEPTION 'this audit row records no operations: it was written by a binary older than the database'
            USING ERRCODE = '55000';
    END IF;
    IF held IS NOT NULL THEN
        UPDATE audit_order_txn SET next_act = next_act + 1
         WHERE ctid = held AND generation = g AND xid = pg_current_xact_id()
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
        INSERT INTO audit_order_txn VALUES (pg_current_xact_id(), n, 1, NEW.ordered_at, g)
            RETURNING ctid INTO held;
        -- Open and prepared transactions are at or above the snapshot's
        -- xmin, so only finished ones are removed. No transaction of an
        -- earlier generation is open here.
        IF n % 64 = 0 THEN
            DELETE FROM audit_order_txn WHERE (generation, xid) IN (
                SELECT generation, xid FROM audit_order_txn
                 WHERE (generation, xid) < (g, pg_snapshot_xmin(pg_current_snapshot()))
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
