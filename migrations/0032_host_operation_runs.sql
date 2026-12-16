-- Deterministic host-operation bridge runs.
--
-- The host workflow callback table also carries fixed deterministic
-- host operations executed by the plugin (`board_run_host_operation`):
-- `kind` distinguishes shell workflow commands from host operations,
-- `operation` names the fixed operation, `args_json` stores its arguments
-- (validated by the callback), and `result_json` persists the structured
-- result object reported by the host. Legacy shell rows default to
-- `workflow-command` with empty args/result objects.
ALTER TABLE workflow_command_runs ADD COLUMN kind TEXT NOT NULL DEFAULT 'workflow-command';
ALTER TABLE workflow_command_runs ADD COLUMN operation TEXT;
ALTER TABLE workflow_command_runs ADD COLUMN args_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE workflow_command_runs ADD COLUMN result_json TEXT NOT NULL DEFAULT '{}';
