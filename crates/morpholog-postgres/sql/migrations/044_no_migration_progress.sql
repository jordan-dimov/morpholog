-- Only migration 27 prepared in steps and kept its progress here. No
-- CASCADE: something of the deployment's own that reads the table stops
-- the drop.
DROP TABLE IF EXISTS morpholog.migration_progress;
