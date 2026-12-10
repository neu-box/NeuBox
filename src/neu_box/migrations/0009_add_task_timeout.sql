-- Optional per-task execution timeout.  NULL keeps the pre-feature semantics:
-- no execution limit.  Queue waiting is not covered by this deadline.
--
-- execution_started_at and deadline_at are wall-clock metadata for display and
-- forensics.  The live deadline is enforced with a monotonic clock.  Running
-- tasks are still failed (not resumed) after a Worker restart, so this feature
-- intentionally does not reconstruct background timeout supervision.
ALTER TABLE tasks ADD COLUMN timeout_seconds REAL;
ALTER TABLE tasks ADD COLUMN effective_timeout_seconds REAL;
ALTER TABLE tasks ADD COLUMN execution_started_at REAL;
ALTER TABLE tasks ADD COLUMN deadline_at REAL;
-- 0 marks rows that predate this migration (or otherwise lack timeout
-- metadata). Recovery may compute effective_timeout_seconds once for such
-- queued rows; 1 means the effective value was persisted at submit and must
-- never be refreshed from a later config change.
ALTER TABLE tasks ADD COLUMN timeout_metadata_version INTEGER NOT NULL DEFAULT 0;
