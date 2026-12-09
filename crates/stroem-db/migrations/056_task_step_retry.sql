-- Retry on `type: task` steps (spec
-- docs/superpowers/specs/2026-12-09-task-step-retry-design.md):
--
-- job.parent_step_attempt — the `retry_attempt` of the parent step row a
--   `type: task` child was created for (§ 4.1). NULL for every other job and
--   for a child created before this migration or by an older replica (an
--   "unstamped" child counts as attempt 0).
-- job_step.input_template — the step's input at row creation, written only
--   while the server switch `task_step_retry` is on (§ 4.3). A row with a
--   template is eligible for a task-step retry; dispatch renders it.
--
-- Nullable columns with no default change only the catalog: no rewrite, no
-- scan, so no manual pre-run.
--
-- IF NOT EXISTS: a rollback deletes this migration's history row and keeps
-- the columns, so the next upgrade runs this file again.
ALTER TABLE job ADD COLUMN IF NOT EXISTS parent_step_attempt INTEGER;
ALTER TABLE job_step ADD COLUMN IF NOT EXISTS input_template JSONB;
