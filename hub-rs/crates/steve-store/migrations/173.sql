-- 173: record whether a pending attempt cancellation waits until session/prompt is written.
ALTER TABLE runtime_attempts
    ADD COLUMN cancel_after_prompt INTEGER NOT NULL DEFAULT 0 CHECK (cancel_after_prompt IN (0, 1));
