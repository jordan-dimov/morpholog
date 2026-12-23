-- A derived claim is computed when it is read, so nothing keeps a copy of
-- it. The copies held no record: each could be computed again. The guides
-- called the schema droppable, so it may already be gone.
--
-- These drops refuse while anything still reads the tables. `migrate`
-- looks for that before it applies any migration, and names what to drop.
DROP TABLE IF EXISTS morpholog_read.derived_active;
DROP TABLE IF EXISTS morpholog_read.derived_claims;
DROP TABLE IF EXISTS morpholog_read.derived_refreshes;
DROP SCHEMA IF EXISTS morpholog_read;
