-- How many times a worker leased the row for delivery, from this migration
-- on: a row enqueued before it starts at 0 whatever its attempts. A lease
-- does not show that the worker reached the receiver, so this is not a
-- count of delivery attempts. Leases taken to compensate are not counted.

ALTER TABLE morpholog.outbox ADD COLUMN lease_count int NOT NULL DEFAULT 0;
