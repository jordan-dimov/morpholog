-- Claims are kept in parts, so that one predicate's can be stored apart
-- from the rest. Today's table becomes the shared part, where every
-- predicate stays until an operator moves it: no row is copied and no
-- index is built again. `claims` is the whole, and PostgreSQL sends each
-- claim to its part.
--
-- The whole has no key. Each part has its own, and a predicate is in one
-- part only.
--
-- A view follows the table it was made over, whatever its name becomes,
-- and would go on reading the shared part alone. So each view is made
-- again from its own definition: it keeps its identity, its owner, its
-- grants and what it shows. What cannot be made again this way is named,
-- and nothing is changed.
LOCK TABLE morpholog.claims IN ACCESS EXCLUSIVE MODE;

DO $$
DECLARE
    path     text := current_setting('search_path');
    held     text;
    reader   record;
    given    record;
BEGIN
    -- Every name below is then written with its schema.
    PERFORM set_config('search_path', 'pg_catalog', true);

    SELECT string_agg(what, '; ' ORDER BY what) INTO held FROM (
        SELECT DISTINCT pg_describe_object(d.classid, d.objid, 0) AS what
          FROM pg_depend d
          LEFT JOIN pg_rewrite w ON d.classid = 'pg_rewrite'::regclass AND w.oid = d.objid
          LEFT JOIN pg_class v ON v.oid = w.ev_class
         WHERE d.refclassid = 'pg_class'::regclass AND d.refobjid = 'morpholog.claims'::regclass
           AND CASE d.classid
                   WHEN 'pg_rewrite'::regclass THEN v.relkind <> 'v' OR w.ev_type <> '1'
                   WHEN 'pg_class'::regclass THEN d.objid NOT IN (
                       SELECT indexrelid FROM pg_index WHERE indrelid = d.refobjid
                       UNION ALL SELECT reltoastrelid FROM pg_class WHERE oid = d.refobjid)
                   WHEN 'pg_constraint'::regclass THEN d.objid NOT IN (
                       SELECT oid FROM pg_constraint WHERE conrelid = d.refobjid AND contype <> 'f')
                   WHEN 'pg_type'::regclass THEN false
                   WHEN 'pg_attrdef'::regclass THEN false
                   WHEN 'pg_statistic_ext'::regclass THEN false
                   ELSE true
               END
        UNION ALL
        SELECT 'row security on table morpholog.claims' FROM pg_class
         WHERE oid = 'morpholog.claims'::regclass AND relrowsecurity
        UNION ALL
        SELECT format('view %s, which belongs to %s', v.oid::regclass, v.relowner::regrole)
          FROM pg_class v
         WHERE v.relkind = 'v' AND NOT pg_has_role(v.relowner, 'USAGE')
           AND EXISTS (SELECT FROM pg_rewrite w JOIN pg_depend d
                           ON d.classid = 'pg_rewrite'::regclass AND d.objid = w.oid
                        WHERE w.ev_class = v.oid AND d.refclassid = 'pg_class'::regclass
                          AND d.refobjid = 'morpholog.claims'::regclass)
    ) found;
    IF held IS NOT NULL THEN
        RAISE EXCEPTION 'the claims table cannot be put in parts while these are made over it: %', held
            USING ERRCODE = 'dependent_objects_still_exist',
                  HINT = 'save what you need of each and drop it, migrate, then make it again. A view that belongs to another role needs no dropping when a superuser migrates.';
    END IF;

    CREATE TEMPORARY TABLE claims_readers ON COMMIT DROP AS
        SELECT DISTINCT v.oid::regclass::text AS name, v.reloptions AS options,
               pg_get_viewdef(v.oid) AS body
          FROM pg_depend d
          JOIN pg_rewrite w ON w.oid = d.objid
          JOIN pg_class v ON v.oid = w.ev_class
         WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass
           AND d.refobjid = 'morpholog.claims'::regclass;

    ALTER TABLE morpholog.claims RENAME TO claims_shared;
    CREATE TABLE morpholog.claims (
        LIKE morpholog.claims_shared INCLUDING DEFAULTS INCLUDING GENERATED INCLUDING CONSTRAINTS
    ) PARTITION BY LIST (predicate_name);
    ALTER TABLE morpholog.claims ATTACH PARTITION morpholog.claims_shared DEFAULT;

    FOR given IN
        SELECT a.privilege_type AS privilege, a.is_grantable,
               CASE a.grantee WHEN 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END AS grantee
          FROM pg_class c, aclexplode(c.relacl) a
         WHERE c.oid = 'morpholog.claims_shared'::regclass AND a.grantee <> c.relowner
    LOOP
        EXECUTE format('GRANT %s ON morpholog.claims TO %s%s', given.privilege, given.grantee,
                       CASE WHEN given.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END);
        EXECUTE format('REVOKE %s ON morpholog.claims_shared FROM %s CASCADE',
                       given.privilege, given.grantee);
    END LOOP;

    FOR reader IN SELECT * FROM claims_readers LOOP
        EXECUTE format('CREATE OR REPLACE VIEW %s %s AS %s', reader.name,
                       'WITH (' || array_to_string(reader.options, ', ') || ')', reader.body);
    END LOOP;

    PERFORM set_config('search_path', path, true);
END $$;
