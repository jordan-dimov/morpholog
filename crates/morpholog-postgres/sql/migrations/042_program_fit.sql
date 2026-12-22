-- Claims carry no field names: a rule reads them by position. A programme
-- that gives a predicate other fields than its stored claims have misses
-- those claims, or reads one field as another, and says nothing. So the
-- database keeps what its claims' fields are, and which programmes were
-- checked against that, and records no commit by any other.
--
-- It says that a programme reads the claims as they were written. It does
-- not say that the state meets the programme's rules, or that anyone
-- authorised the programme to govern here.

-- The fields of each predicate, in position order: [{"name", "kind"}, ...],
-- the kind as a stored value is tagged. A change closes the row and opens
-- another, so what an operator once declared stays on record.
CREATE TABLE morpholog.claim_fields (
    predicate_name  text         NOT NULL,
    fields          jsonb        NOT NULL CHECK (jsonb_typeof(fields) = 'array'),
    -- The programmes it was read from.
    declared_in     text[]       NOT NULL,
    set_at          timestamptz  NOT NULL DEFAULT now(),
    set_by          text         NOT NULL DEFAULT session_user,
    -- Why an operator took this for claims it is not proven for, and the
    -- programmes that admitted those, null where none is recorded.
    reason          text,
    unproven        jsonb,
    replaced_at     timestamptz,
    PRIMARY KEY (predicate_name, set_at),
    CHECK (reason IS NOT NULL OR unproven IS NULL)
);
CREATE UNIQUE INDEX claim_fields_current ON morpholog.claim_fields (predicate_name)
    WHERE replaced_at IS NULL;

-- The programmes that declare exactly the fields above.
CREATE TABLE morpholog.program_fit (
    model_hash      text         PRIMARY KEY CHECK (model_hash ~ '^sha256:[0-9a-f]{64}$'),
    fitted_at       timestamptz  NOT NULL DEFAULT now(),
    fitted_by       text         NOT NULL DEFAULT session_user
);

-- Where `declares`, a map from predicate to fields, differs from what is
-- known here; empty where it does not. `programs` are the hashes it was
-- declared under: claims whose fields nobody has named yet, and that only
-- these admitted, have the fields it says.
CREATE FUNCTION morpholog.compare_fields(declares jsonb, programs text[]) RETURNS jsonb
LANGUAGE plpgsql STABLE SET search_path = morpholog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
    p         record;
    known     jsonb;
    misfits   jsonb;
    others    jsonb;
    problems  jsonb := '[]';
BEGIN
    FOR p IN SELECT d.key AS name, d.value AS fields FROM jsonb_each(declares) d ORDER BY d.key
    LOOP
        known := (SELECT s.fields FROM claim_fields s
                   WHERE s.predicate_name = p.name AND s.replaced_at IS NULL);
        IF known = p.fields THEN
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
        ELSIF known IS NOT NULL THEN
            problems := problems || jsonb_build_object('problem', 'other_fields',
                'predicate', p.name, 'known', known,
                'claims', EXISTS (SELECT 1 FROM claims c WHERE c.predicate_name = p.name));
        ELSE
            others := (SELECT jsonb_agg(h.model_hash ORDER BY h.model_hash)
                         FROM (SELECT DISTINCT a.model_hash
                                 FROM claims c
                                 LEFT JOIN audit a ON a.transition_id = c.asserted_in
                                WHERE c.predicate_name = p.name) h
                        WHERE h.model_hash IS NULL OR h.model_hash <> ALL (programs));
            IF others IS NOT NULL THEN
                problems := problems || jsonb_build_object('problem', 'fields_unknown',
                    'predicate', p.name, 'admitted_by', others);
            END IF;
        END IF;
    END LOOP;
    RETURN problems;
END $$;
REVOKE ALL ON FUNCTION morpholog.compare_fields(jsonb, text[]) FROM PUBLIC;

-- What anyone who reads or writes may ask: where the programme differs.
CREATE FUNCTION morpholog.program_misfits(hash text, declares jsonb) RETURNS jsonb
LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path = morpholog, pg_temp AS $$
#variable_conflict use_variable
BEGIN
    IF EXISTS (SELECT 1 FROM program_fit f WHERE f.model_hash = hash) THEN
        RETURN '[]';
    END IF;
    RETURN compare_fields(declares, ARRAY[hash]);
END $$;
REVOKE ALL ON FUNCTION morpholog.program_misfits(text, jsonb) FROM PUBLIC;

-- The same question inside a writer's first proposal. Where nothing
-- differs, the programme is recorded with the proposal and not without it,
-- and so are the fields of predicates this database has not seen. It
-- changes nothing that is known already. It believes the caller that
-- `hash` declares `declares`: the check is for honest processes, and a
-- login that sends SQL of its own can record a hash that does not fit.
-- Two programmes that name one new predicate differently are only kept
-- apart by serializable isolation, so it asks for that.
CREATE FUNCTION morpholog.fit_program(hash text, declares jsonb) RETURNS jsonb
LANGUAGE plpgsql SECURITY DEFINER SET search_path = morpholog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
    problems jsonb := program_misfits(hash, declares);
BEGIN
    IF current_setting('transaction_isolation') <> 'serializable' THEN
        RAISE EXCEPTION 'fields are recorded in a serializable transaction only, and this one is %',
            current_setting('transaction_isolation') USING ERRCODE = '25000';
    END IF;
    IF problems = '[]' THEN
        INSERT INTO claim_fields (predicate_name, fields, declared_in)
        SELECT d.key, d.value, ARRAY[hash] FROM jsonb_each(declares) d
         WHERE NOT EXISTS (SELECT 1 FROM claim_fields s
                            WHERE s.predicate_name = d.key AND s.replaced_at IS NULL)
            ON CONFLICT DO NOTHING;
        INSERT INTO program_fit (model_hash) VALUES (hash) ON CONFLICT DO NOTHING;
    END IF;
    RETURN problems;
END $$;
REVOKE ALL ON FUNCTION morpholog.fit_program(text, jsonb) FROM PUBLIC;

-- The owner's act, and the only way to change known fields. A claim that
-- holds other kinds is refused whatever the owner says. Where claims exist
-- and it is not proven that they were written this way, it takes a reason.
-- Every programme is checked again after a change.
CREATE FUNCTION morpholog.declare_fields(declares jsonb, programs text[], reason text)
RETURNS jsonb
LANGUAGE plpgsql SET search_path = morpholog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
    found    jsonb := compare_fields(declares, programs);
    refused  jsonb;
    changed  text[];
BEGIN
    IF current_setting('transaction_isolation') <> 'serializable' THEN
        RAISE EXCEPTION 'fields are recorded in a serializable transaction only, and this one is %',
            current_setting('transaction_isolation') USING ERRCODE = '25000';
    END IF;
    refused := (SELECT jsonb_agg(f.v ORDER BY f.i)
                  FROM jsonb_array_elements(found) WITH ORDINALITY f(v, i)
                 WHERE f.v ->> 'problem' = 'stored_shape'
                    OR reason IS NULL AND NOT (f.v ->> 'problem' = 'other_fields'
                                               AND NOT (f.v -> 'claims')::boolean));
    IF refused IS NOT NULL THEN
        RETURN refused;
    END IF;
    WITH closed AS (
        UPDATE claim_fields s SET replaced_at = now()
          FROM jsonb_each(declares) d
         WHERE s.predicate_name = d.key AND s.replaced_at IS NULL AND s.fields <> d.value
        RETURNING s.predicate_name)
    SELECT array_agg(c.predicate_name) INTO changed FROM closed c;
    INSERT INTO claim_fields (predicate_name, fields, declared_in, reason, unproven)
    SELECT d.key, d.value, programs,
           CASE WHEN f.v ->> 'problem' = 'fields_unknown' OR (f.v -> 'claims')::boolean
                THEN reason END,
           f.v -> 'admitted_by'
      FROM jsonb_each(declares) d
      LEFT JOIN jsonb_array_elements(found) f(v) ON f.v ->> 'predicate' = d.key
     WHERE NOT EXISTS (SELECT 1 FROM claim_fields s
                        WHERE s.predicate_name = d.key AND s.replaced_at IS NULL);
    IF changed IS NOT NULL THEN
        DELETE FROM program_fit;
    END IF;
    RETURN '[]';
END $$;
REVOKE ALL ON FUNCTION morpholog.declare_fields(jsonb, text[], text) FROM PUBLIC;

-- Every route to a commit writes an audit row, a process started before
-- this table included.
CREATE FUNCTION morpholog.audit_program_fits() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = morpholog, pg_temp
SET enable_seqscan = off AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM program_fit f WHERE f.model_hash = NEW.model_hash) THEN
        RAISE EXCEPTION 'programme % has not been checked against the claims this database holds, so nothing was committed',
            coalesce(NEW.model_hash, 'without a hash')
            USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END $$;
REVOKE ALL ON FUNCTION morpholog.audit_program_fits() FROM PUBLIC;

CREATE TRIGGER audit_program_fits BEFORE INSERT ON morpholog.audit
    FOR EACH ROW EXECUTE FUNCTION morpholog.audit_program_fits();
