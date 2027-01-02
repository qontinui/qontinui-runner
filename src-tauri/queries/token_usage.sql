--- Phase token usage CRUD operations.

--: PhaseTokenUsageRow(stage_index?, iteration?, model_used?, provider_used?, duration_ms?, cache_creation_tokens?, cache_read_tokens?, cost_microusd?, cost_source?)

--! create_phase_token_usage (stage_index?, iteration?, model_used?, provider_used?, duration_ms?, cache_creation_tokens?, cache_read_tokens?, target_app?, target_page_url?, cost_microusd?, cost_source?)
INSERT INTO phase_token_usage
    (task_run_id, phase, stage_index, iteration, model_used, provider_used,
     input_tokens, output_tokens, cost_cents, duration_ms,
     cache_creation_tokens, cache_read_tokens,
     target_app, target_page_url,
     cost_microusd, cost_source)
VALUES (:task_run_id, :phase, :stage_index, :iteration, :model_used, :provider_used,
        :input_tokens, :output_tokens, :cost_cents, :duration_ms,
        :cache_creation_tokens, :cache_read_tokens,
        :target_app, :target_page_url,
        :cost_microusd, :cost_source);

--! get_phase_token_usage : PhaseTokenUsageRow
SELECT phase, stage_index, iteration, model_used, provider_used,
       input_tokens, output_tokens, cost_cents, duration_ms,
       cache_creation_tokens, cache_read_tokens, created_at,
       cost_microusd, cost_source
FROM phase_token_usage
WHERE task_run_id = :task_run_id
ORDER BY created_at ASC;

--! get_iteration_token_totals
SELECT COALESCE(SUM(input_tokens), 0)::bigint as total_input,
       COALESCE(SUM(output_tokens), 0)::bigint as total_output
FROM phase_token_usage
WHERE task_run_id = :task_run_id AND iteration = :iteration;

--! update_task_run_token_totals
UPDATE task_runs SET
    total_input_tokens = COALESCE((SELECT SUM(input_tokens) FROM phase_token_usage WHERE task_run_id = :task_run_id), 0)::bigint,
    total_output_tokens = COALESCE((SELECT SUM(output_tokens) FROM phase_token_usage WHERE task_run_id = :task_run_id), 0)::bigint,
    total_cost_cents = (
        SELECT CASE WHEN COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)) > 0
                    THEN round((COALESCE(SUM(cost_microusd), 0)
                                + 10000 * COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)) / 10000.0)::bigint
               END
        FROM phase_token_usage WHERE task_run_id = :task_run_id)
WHERE id = :task_run_id;
