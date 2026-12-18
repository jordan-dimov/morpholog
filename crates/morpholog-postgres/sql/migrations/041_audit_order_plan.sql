-- The audit trigger finds its transaction's row by the row's address. Once
-- the table's statistics said it was tiny, PostgreSQL scanned it instead,
-- and under serializable isolation a scan conflicts with every other
-- writer's insert: independent writers of several acts each had to retry.
-- The setting discourages a scan in this function's queries and is
-- restored when the function returns. The body does not change.

ALTER FUNCTION morpholog.audit_order_assign() SET enable_seqscan = off;
