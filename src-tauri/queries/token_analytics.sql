--- Token usage analytics queries for the LLM Observability dashboard.
---
--- Every cost aggregate returns the same seven columns, so a caller can tell an
--- exact figure from an incomplete one:
---   precise_microusd      SUM(cost_microusd), the exact amount
---   legacy_cents          SUM(cost_cents) of the rows that have no exact amount
---   priced_calls, unpriced_calls
---                         a call is UNPRICED when nothing recorded a cost for it:
---                         no cost_microusd, no cost_source, no positive cost_cents
---   reported_calls, estimated_calls, unknown_source_calls
---                         the calls by cost_source (unknown_source includes unpriced)
--- A group with no priced call has an UNKNOWN cost, never zero, and sorts last.

--! get_daily_cost
SELECT date(created_at)::text as day,
       COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
       COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint as legacy_cents,
       COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0))::bigint as priced_calls,
       COUNT(*) FILTER (WHERE cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)::bigint as unpriced_calls,
       COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_calls,
       COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_calls,
       COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_source_calls,
       COALESCE(SUM(input_tokens), 0)::bigint as total_input_tokens,
       COALESCE(SUM(output_tokens), 0)::bigint as total_output_tokens,
       COUNT(*)::bigint as call_count
FROM phase_token_usage
WHERE created_at >= NOW() - make_interval(days => :days)
GROUP BY date(created_at)
ORDER BY day ASC;

--! get_cost_by_model
SELECT * FROM (
    SELECT model_used,
           COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
           COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint as legacy_cents,
           COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0))::bigint as priced_calls,
           COUNT(*) FILTER (WHERE cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)::bigint as unpriced_calls,
           COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_calls,
           COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_calls,
           COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_source_calls,
           COALESCE(SUM(input_tokens), 0)::bigint as total_input_tokens,
           COALESCE(SUM(output_tokens), 0)::bigint as total_output_tokens,
           COUNT(*)::bigint as call_count,
           COALESCE(AVG(duration_ms), 0)::bigint as avg_duration_ms
    FROM phase_token_usage
    WHERE created_at >= NOW() - make_interval(days => :days)
      AND model_used IS NOT NULL
    GROUP BY model_used
) grouped
ORDER BY CASE WHEN priced_calls > 0 THEN precise_microusd + 10000 * legacy_cents END DESC NULLS LAST;

--! get_cost_by_phase
SELECT * FROM (
    SELECT phase,
           COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
           COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint as legacy_cents,
           COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0))::bigint as priced_calls,
           COUNT(*) FILTER (WHERE cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)::bigint as unpriced_calls,
           COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_calls,
           COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_calls,
           COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_source_calls,
           COALESCE(SUM(input_tokens), 0)::bigint as total_input_tokens,
           COALESCE(SUM(output_tokens), 0)::bigint as total_output_tokens
    FROM phase_token_usage
    WHERE created_at >= NOW() - make_interval(days => :days)
    GROUP BY phase
) grouped
ORDER BY CASE WHEN priced_calls > 0 THEN precise_microusd + 10000 * legacy_cents END DESC NULLS LAST;

--! get_provider_latency
SELECT provider_used,
       COALESCE(AVG(duration_ms), 0)::bigint as avg_duration_ms,
       MIN(duration_ms) as min_duration_ms,
       MAX(duration_ms) as max_duration_ms,
       COUNT(*)::bigint as call_count
FROM phase_token_usage
WHERE created_at >= NOW() - make_interval(days => :days)
  AND provider_used IS NOT NULL
  AND duration_ms IS NOT NULL
GROUP BY provider_used;

--! get_task_run_costs
SELECT * FROM (
    SELECT task_run_id,
           COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
           COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint as legacy_cents,
           COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0))::bigint as priced_calls,
           COUNT(*) FILTER (WHERE cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)::bigint as unpriced_calls,
           COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_calls,
           COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_calls,
           COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_source_calls,
           COALESCE(SUM(input_tokens), 0)::bigint as total_input_tokens,
           COALESCE(SUM(output_tokens), 0)::bigint as total_output_tokens,
           COUNT(*)::bigint as call_count,
           MIN(created_at)::text as started_at
    FROM phase_token_usage
    WHERE created_at >= NOW() - make_interval(days => :days)
    GROUP BY task_run_id
) grouped
ORDER BY CASE WHEN priced_calls > 0 THEN precise_microusd + 10000 * legacy_cents END DESC NULLS LAST
LIMIT :max_results;

--! get_token_usage_totals
SELECT COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
       COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint as legacy_cents,
       COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0))::bigint as priced_calls,
       COUNT(*) FILTER (WHERE cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)::bigint as unpriced_calls,
       COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_calls,
       COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_calls,
       COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_source_calls,
       COALESCE(SUM(input_tokens), 0)::bigint as total_input_tokens,
       COALESCE(SUM(output_tokens), 0)::bigint as total_output_tokens,
       COUNT(*)::bigint as total_calls,
       COALESCE(AVG(duration_ms), 0)::bigint as avg_duration_ms
FROM phase_token_usage
WHERE created_at >= NOW() - make_interval(days => :days);

--! get_unique_models_count
SELECT COUNT(DISTINCT model_used)::bigint as count
FROM phase_token_usage
WHERE created_at >= NOW() - make_interval(days => :days)
  AND model_used IS NOT NULL;

--! get_unique_providers_count
SELECT COUNT(DISTINCT provider_used)::bigint as count
FROM phase_token_usage
WHERE created_at >= NOW() - make_interval(days => :days)
  AND provider_used IS NOT NULL;

--! get_cost_by_target_app
SELECT * FROM (
    SELECT COALESCE(target_app, '(no app)') as target_app,
           COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
           COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint as legacy_cents,
           COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0))::bigint as priced_calls,
           COUNT(*) FILTER (WHERE cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)::bigint as unpriced_calls,
           COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_calls,
           COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_calls,
           COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_source_calls,
           COALESCE(SUM(input_tokens), 0)::bigint as total_input_tokens,
           COALESCE(SUM(output_tokens), 0)::bigint as total_output_tokens,
           COUNT(*)::bigint as call_count,
           COALESCE(AVG(duration_ms), 0)::bigint as avg_duration_ms
    FROM phase_token_usage
    WHERE created_at >= NOW() - make_interval(days => :days)
      AND target_app IS NOT NULL
    GROUP BY target_app
) grouped
ORDER BY CASE WHEN priced_calls > 0 THEN precise_microusd + 10000 * legacy_cents END DESC NULLS LAST;

--! get_cost_by_target_page
SELECT * FROM (
    SELECT COALESCE(target_page_url, '(no page)') as target_page_url,
           COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
           COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint as legacy_cents,
           COUNT(*) FILTER (WHERE NOT (cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0))::bigint as priced_calls,
           COUNT(*) FILTER (WHERE cost_microusd IS NULL AND cost_source IS NULL AND cost_cents <= 0)::bigint as unpriced_calls,
           COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_calls,
           COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_calls,
           COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_source_calls,
           COALESCE(SUM(input_tokens), 0)::bigint as total_input_tokens,
           COALESCE(SUM(output_tokens), 0)::bigint as total_output_tokens,
           COUNT(*)::bigint as call_count
    FROM phase_token_usage
    WHERE created_at >= NOW() - make_interval(days => :days)
      AND target_page_url IS NOT NULL
    GROUP BY target_page_url
) grouped
ORDER BY CASE WHEN priced_calls > 0 THEN precise_microusd + 10000 * legacy_cents END DESC NULLS LAST
LIMIT 50;
