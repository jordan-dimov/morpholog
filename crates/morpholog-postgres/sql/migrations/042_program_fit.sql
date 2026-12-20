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

-- The programme of the last commit was in force, and its own record says
-- so, whoever runs first after the upgrade.
INSERT INTO morpholog.program_fit (model_hash, basis)
SELECT model_hash, 'in_force'
  FROM (SELECT model_hash FROM morpholog.audit
         WHERE transformation_name NOT IN ('morpholog.activate', 'morpholog.baseline')
         ORDER BY audit_order DESC, act_ordinal DESC, committed_at DESC, transition_id DESC
         LIMIT 1) last
 WHERE model_hash IS NOT NULL;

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
