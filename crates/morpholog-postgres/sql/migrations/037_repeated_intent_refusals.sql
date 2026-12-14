-- An act that emits the same intent twice is refused, as a gate is, and
-- the refusal is logged. It was an error, and no error is logged here.
ALTER TABLE morpholog.rejections
    DROP CONSTRAINT rejections_kind_check,
    ADD CONSTRAINT rejections_kind_check
        CHECK (kind IN ('invariant', 'require', 'bind', 'emit'));
