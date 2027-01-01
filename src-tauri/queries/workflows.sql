--- Unified workflow CRUD operations.

--! list_unified_workflows
SELECT id, name, COALESCE(description, '') as description, COALESCE(category, 'general') as category,
       COALESCE(tags, '[]') as tags, COALESCE(setup_steps, '[]') as setup_steps,
       COALESCE(verification_steps, '[]') as verification_steps,
       COALESCE(agentic_steps, '[]') as agentic_steps, COALESCE(completion_steps, '[]') as completion_steps,
       -- 0 at the SQL boundary means "no cap" and is translated to None in
       -- Rust; any positive value is the concrete cap. Clorinde's type
       -- inference wants a non-null i64 here, which is why we use COALESCE
       -- instead of exposing the raw nullable column.
       COALESCE(max_iterations, 0) as max_iterations, COALESCE(provider, '') as provider, COALESCE(model, '') as model,
       skip_ai_summary, created_at, updated_at, COALESCE(log_source_selection, '"default"') as log_source_selection,
       COALESCE(context_ids, '[]') as context_ids, COALESCE(disabled_context_ids, '[]') as disabled_context_ids,
       COALESCE(auto_include_contexts, true) as auto_include_contexts, COALESCE(prompt_template, '') as prompt_template,
       COALESCE(log_watch_enabled, true) as log_watch_enabled, COALESCE(health_check_enabled, true) as health_check_enabled,
       COALESCE(health_check_urls, '[]') as health_check_urls, COALESCE(timeout_seconds, 0) as timeout_seconds,
       COALESCE(preflight_check_enabled, true) as preflight_check_enabled, COALESCE(generated_by_task_run_id, '') as generated_by_task_run_id,
       COALESCE(enable_sweep, false) as enable_sweep, COALESCE(max_sweep_iterations, 5) as max_sweep_iterations,
       COALESCE(stages, '[]') as stages, COALESCE(stop_on_failure, false) as stop_on_failure,
       COALESCE(reflection_mode, true) as reflection_mode, COALESCE(model_overrides, '{}') as model_overrides,
       COALESCE(approval_gate, false) as approval_gate,
       COALESCE(completion_prompts_first, false) as completion_prompts_first,
       COALESCE(is_favorite, false) as is_favorite,
       COALESCE(dependency_graph, '') as dependency_graph, COALESCE(cost_annotations, '') as cost_annotations,
       COALESCE(quality_report, '') as quality_report, COALESCE(acceptance_criteria, '') as acceptance_criteria,
       COALESCE(constraint_overrides, '{}') as constraint_overrides,
       COALESCE(ai_reviewed, true) as ai_reviewed, COALESCE(workflow_architecture, '') as workflow_architecture,
       COALESCE(rollback_policy, '') as rollback_policy,
       COALESCE(strict_cwd, false) as strict_cwd, COALESCE(tool_tags, '[]') as tool_tags,
       COALESCE(enforce_token_budget, false) as enforce_token_budget,
       COALESCE(flow_control_json, '') as flow_control_json, COALESCE(phase_timeouts_json, '') as phase_timeouts_json,
       COALESCE(htn_enabled, false) as htn_enabled, COALESCE(htn_ui_bridge_url, '') as htn_ui_bridge_url, COALESCE(htn_state_machine_path, '') as htn_state_machine_path
FROM unified_workflows
ORDER BY is_favorite DESC, updated_at DESC;

--! get_unified_workflow
SELECT id, name, COALESCE(description, '') as description, COALESCE(category, 'general') as category,
       COALESCE(tags, '[]') as tags, COALESCE(setup_steps, '[]') as setup_steps,
       COALESCE(verification_steps, '[]') as verification_steps,
       COALESCE(agentic_steps, '[]') as agentic_steps, COALESCE(completion_steps, '[]') as completion_steps,
       -- 0 at the SQL boundary means "no cap" and is translated to None in
       -- Rust; any positive value is the concrete cap. Clorinde's type
       -- inference wants a non-null i64 here, which is why we use COALESCE
       -- instead of exposing the raw nullable column.
       COALESCE(max_iterations, 0) as max_iterations, COALESCE(provider, '') as provider, COALESCE(model, '') as model,
       skip_ai_summary, created_at, updated_at, COALESCE(log_source_selection, '"default"') as log_source_selection,
       COALESCE(context_ids, '[]') as context_ids, COALESCE(disabled_context_ids, '[]') as disabled_context_ids,
       COALESCE(auto_include_contexts, true) as auto_include_contexts, COALESCE(prompt_template, '') as prompt_template,
       COALESCE(log_watch_enabled, true) as log_watch_enabled, COALESCE(health_check_enabled, true) as health_check_enabled,
       COALESCE(health_check_urls, '[]') as health_check_urls, COALESCE(timeout_seconds, 0) as timeout_seconds,
       COALESCE(preflight_check_enabled, true) as preflight_check_enabled, COALESCE(generated_by_task_run_id, '') as generated_by_task_run_id,
       COALESCE(enable_sweep, false) as enable_sweep, COALESCE(max_sweep_iterations, 5) as max_sweep_iterations,
       COALESCE(stages, '[]') as stages, COALESCE(stop_on_failure, false) as stop_on_failure,
       COALESCE(reflection_mode, true) as reflection_mode, COALESCE(model_overrides, '{}') as model_overrides,
       COALESCE(approval_gate, false) as approval_gate,
       COALESCE(completion_prompts_first, false) as completion_prompts_first,
       COALESCE(is_favorite, false) as is_favorite,
       COALESCE(dependency_graph, '') as dependency_graph, COALESCE(cost_annotations, '') as cost_annotations,
       COALESCE(quality_report, '') as quality_report, COALESCE(acceptance_criteria, '') as acceptance_criteria,
       COALESCE(constraint_overrides, '{}') as constraint_overrides,
       COALESCE(ai_reviewed, true) as ai_reviewed, COALESCE(workflow_architecture, '') as workflow_architecture,
       COALESCE(rollback_policy, '') as rollback_policy,
       COALESCE(strict_cwd, false) as strict_cwd, COALESCE(tool_tags, '[]') as tool_tags,
       COALESCE(enforce_token_budget, false) as enforce_token_budget,
       COALESCE(flow_control_json, '') as flow_control_json, COALESCE(phase_timeouts_json, '') as phase_timeouts_json,
       COALESCE(htn_enabled, false) as htn_enabled, COALESCE(htn_ui_bridge_url, '') as htn_ui_bridge_url, COALESCE(htn_state_machine_path, '') as htn_state_machine_path
FROM unified_workflows
WHERE id = :id;

--! get_unified_workflow_by_name
SELECT id, name, COALESCE(description, '') as description, COALESCE(category, 'general') as category,
       COALESCE(tags, '[]') as tags, COALESCE(setup_steps, '[]') as setup_steps,
       COALESCE(verification_steps, '[]') as verification_steps,
       COALESCE(agentic_steps, '[]') as agentic_steps, COALESCE(completion_steps, '[]') as completion_steps,
       -- 0 at the SQL boundary means "no cap" and is translated to None in
       -- Rust; any positive value is the concrete cap. Clorinde's type
       -- inference wants a non-null i64 here, which is why we use COALESCE
       -- instead of exposing the raw nullable column.
       COALESCE(max_iterations, 0) as max_iterations, COALESCE(provider, '') as provider, COALESCE(model, '') as model,
       skip_ai_summary, created_at, updated_at, COALESCE(log_source_selection, '"default"') as log_source_selection,
       COALESCE(context_ids, '[]') as context_ids, COALESCE(disabled_context_ids, '[]') as disabled_context_ids,
       COALESCE(auto_include_contexts, true) as auto_include_contexts, COALESCE(prompt_template, '') as prompt_template,
       COALESCE(log_watch_enabled, true) as log_watch_enabled, COALESCE(health_check_enabled, true) as health_check_enabled,
       COALESCE(health_check_urls, '[]') as health_check_urls, COALESCE(timeout_seconds, 0) as timeout_seconds,
       COALESCE(preflight_check_enabled, true) as preflight_check_enabled, COALESCE(generated_by_task_run_id, '') as generated_by_task_run_id,
       COALESCE(enable_sweep, false) as enable_sweep, COALESCE(max_sweep_iterations, 5) as max_sweep_iterations,
       COALESCE(stages, '[]') as stages, COALESCE(stop_on_failure, false) as stop_on_failure,
       COALESCE(reflection_mode, true) as reflection_mode, COALESCE(model_overrides, '{}') as model_overrides,
       COALESCE(approval_gate, false) as approval_gate,
       COALESCE(completion_prompts_first, false) as completion_prompts_first,
       COALESCE(is_favorite, false) as is_favorite,
       COALESCE(dependency_graph, '') as dependency_graph, COALESCE(cost_annotations, '') as cost_annotations,
       COALESCE(quality_report, '') as quality_report, COALESCE(acceptance_criteria, '') as acceptance_criteria,
       COALESCE(constraint_overrides, '{}') as constraint_overrides,
       COALESCE(ai_reviewed, true) as ai_reviewed, COALESCE(workflow_architecture, '') as workflow_architecture,
       COALESCE(rollback_policy, '') as rollback_policy,
       COALESCE(strict_cwd, false) as strict_cwd, COALESCE(tool_tags, '[]') as tool_tags,
       COALESCE(enforce_token_budget, false) as enforce_token_budget,
       COALESCE(flow_control_json, '') as flow_control_json, COALESCE(phase_timeouts_json, '') as phase_timeouts_json,
       COALESCE(htn_enabled, false) as htn_enabled, COALESCE(htn_ui_bridge_url, '') as htn_ui_bridge_url, COALESCE(htn_state_machine_path, '') as htn_state_machine_path
FROM unified_workflows
WHERE name = :name
LIMIT 1;

--! create_unified_workflow (max_iterations?, description?, provider?, model?, timeout_seconds?, prompt_template?, generated_by_task_run_id?, dependency_graph?, cost_annotations?, quality_report?, acceptance_criteria?, workflow_architecture?, rollback_policy?, flow_control_json?, phase_timeouts_json?, htn_ui_bridge_url?, htn_state_machine_path?)
INSERT INTO unified_workflows (
    id, name, description, category, tags, setup_steps, verification_steps,
    agentic_steps, completion_steps, max_iterations, timeout_seconds, provider, model,
    skip_ai_summary, log_source_selection,
    context_ids, disabled_context_ids, auto_include_contexts, prompt_template,
    log_watch_enabled, health_check_enabled, health_check_urls, preflight_check_enabled,
    generated_by_task_run_id, enable_sweep, max_sweep_iterations,
    stages, stop_on_failure, reflection_mode, model_overrides, approval_gate,
    completion_prompts_first, dependency_graph, cost_annotations, quality_report,
    acceptance_criteria, constraint_overrides, ai_reviewed, workflow_architecture,
    strict_cwd, tool_tags, rollback_policy, enforce_token_budget,
    flow_control_json, phase_timeouts_json,
    htn_enabled, htn_ui_bridge_url, htn_state_machine_path, sync_pending
) VALUES (
    :id, :name, :description, :category, :tags, :setup_steps, :verification_steps,
    :agentic_steps, :completion_steps, :max_iterations, :timeout_seconds, :provider, :model,
    :skip_ai_summary, :log_source_selection,
    :context_ids, :disabled_context_ids, :auto_include_contexts, :prompt_template,
    :log_watch_enabled, :health_check_enabled, :health_check_urls, :preflight_check_enabled,
    :generated_by_task_run_id, :enable_sweep, :max_sweep_iterations,
    :stages, :stop_on_failure, :reflection_mode, :model_overrides, :approval_gate,
    :completion_prompts_first, :dependency_graph, :cost_annotations, :quality_report,
    :acceptance_criteria, :constraint_overrides, :ai_reviewed, :workflow_architecture,
    :strict_cwd, :tool_tags, :rollback_policy, :enforce_token_budget,
    :flow_control_json, :phase_timeouts_json,
    :htn_enabled, :htn_ui_bridge_url, :htn_state_machine_path, :sync_pending
)
RETURNING id;

--! upsert_unified_workflow_from_web (max_iterations?, description?, provider?, model?, timeout_seconds?, prompt_template?, generated_by_task_run_id?, dependency_graph?, cost_annotations?, quality_report?, acceptance_criteria?, workflow_architecture?, rollback_policy?, flow_control_json?, phase_timeouts_json?, htn_ui_bridge_url?, htn_state_machine_path?)
-- One full row as the web backend (or a backup file) holds it. The id is kept,
-- every column the web copy carries is written, and a task run this database
-- does not hold is stored as NULL rather than refused by the foreign key.
-- Never overwrites a row holding an edit that was not sent: such a row matches
-- the conflict but not the WHERE, so nothing is returned.
INSERT INTO unified_workflows (
    id, name, description, category, tags, setup_steps, verification_steps,
    agentic_steps, completion_steps, max_iterations, timeout_seconds, provider, model,
    skip_ai_summary, log_source_selection,
    context_ids, disabled_context_ids, auto_include_contexts, prompt_template,
    log_watch_enabled, health_check_enabled, health_check_urls, preflight_check_enabled,
    generated_by_task_run_id, enable_sweep, max_sweep_iterations,
    stages, stop_on_failure, reflection_mode, model_overrides, approval_gate,
    completion_prompts_first, dependency_graph, cost_annotations, quality_report,
    acceptance_criteria, constraint_overrides, ai_reviewed, workflow_architecture,
    strict_cwd, tool_tags, rollback_policy, enforce_token_budget,
    flow_control_json, phase_timeouts_json,
    htn_enabled, htn_ui_bridge_url, htn_state_machine_path,
    is_favorite, created_at, updated_at, sync_pending
) VALUES (
    :id, :name, :description, :category, :tags, :setup_steps, :verification_steps,
    :agentic_steps, :completion_steps, :max_iterations, :timeout_seconds, :provider, :model,
    :skip_ai_summary, :log_source_selection,
    :context_ids, :disabled_context_ids, :auto_include_contexts, :prompt_template,
    :log_watch_enabled, :health_check_enabled, :health_check_urls, :preflight_check_enabled,
    (SELECT id FROM task_runs WHERE id = :generated_by_task_run_id), :enable_sweep, :max_sweep_iterations,
    :stages, :stop_on_failure, :reflection_mode, :model_overrides, :approval_gate,
    :completion_prompts_first, :dependency_graph, :cost_annotations, :quality_report,
    :acceptance_criteria, :constraint_overrides, :ai_reviewed, :workflow_architecture,
    :strict_cwd, :tool_tags, :rollback_policy, :enforce_token_budget,
    :flow_control_json, :phase_timeouts_json,
    :htn_enabled, :htn_ui_bridge_url, :htn_state_machine_path,
    :is_favorite, :created_at, :updated_at, false
)
ON CONFLICT (id) DO UPDATE SET
    name = EXCLUDED.name,
    description = EXCLUDED.description,
    category = EXCLUDED.category,
    tags = EXCLUDED.tags,
    setup_steps = EXCLUDED.setup_steps,
    verification_steps = EXCLUDED.verification_steps,
    agentic_steps = EXCLUDED.agentic_steps,
    completion_steps = EXCLUDED.completion_steps,
    max_iterations = EXCLUDED.max_iterations,
    timeout_seconds = EXCLUDED.timeout_seconds,
    provider = EXCLUDED.provider,
    model = EXCLUDED.model,
    skip_ai_summary = EXCLUDED.skip_ai_summary,
    log_source_selection = EXCLUDED.log_source_selection,
    context_ids = EXCLUDED.context_ids,
    disabled_context_ids = EXCLUDED.disabled_context_ids,
    auto_include_contexts = EXCLUDED.auto_include_contexts,
    prompt_template = EXCLUDED.prompt_template,
    log_watch_enabled = EXCLUDED.log_watch_enabled,
    health_check_enabled = EXCLUDED.health_check_enabled,
    health_check_urls = EXCLUDED.health_check_urls,
    preflight_check_enabled = EXCLUDED.preflight_check_enabled,
    generated_by_task_run_id = COALESCE(EXCLUDED.generated_by_task_run_id, unified_workflows.generated_by_task_run_id),
    enable_sweep = EXCLUDED.enable_sweep,
    max_sweep_iterations = EXCLUDED.max_sweep_iterations,
    stages = EXCLUDED.stages,
    stop_on_failure = EXCLUDED.stop_on_failure,
    reflection_mode = EXCLUDED.reflection_mode,
    model_overrides = EXCLUDED.model_overrides,
    approval_gate = EXCLUDED.approval_gate,
    completion_prompts_first = EXCLUDED.completion_prompts_first,
    dependency_graph = EXCLUDED.dependency_graph,
    cost_annotations = EXCLUDED.cost_annotations,
    quality_report = EXCLUDED.quality_report,
    acceptance_criteria = EXCLUDED.acceptance_criteria,
    constraint_overrides = EXCLUDED.constraint_overrides,
    ai_reviewed = EXCLUDED.ai_reviewed,
    workflow_architecture = EXCLUDED.workflow_architecture,
    strict_cwd = EXCLUDED.strict_cwd,
    tool_tags = EXCLUDED.tool_tags,
    rollback_policy = EXCLUDED.rollback_policy,
    enforce_token_budget = EXCLUDED.enforce_token_budget,
    flow_control_json = EXCLUDED.flow_control_json,
    phase_timeouts_json = EXCLUDED.phase_timeouts_json,
    htn_enabled = EXCLUDED.htn_enabled,
    htn_ui_bridge_url = EXCLUDED.htn_ui_bridge_url,
    htn_state_machine_path = EXCLUDED.htn_state_machine_path,
    is_favorite = EXCLUDED.is_favorite,
    updated_at = EXCLUDED.updated_at,
    sync_pending = EXCLUDED.sync_pending
WHERE COALESCE(unified_workflows.sync_pending, false) = false
RETURNING id;

--! update_unified_workflow (max_iterations?, description?, provider?, model?, timeout_seconds?, prompt_template?, dependency_graph?, cost_annotations?, quality_report?, acceptance_criteria?, workflow_architecture?, rollback_policy?, flow_control_json?, phase_timeouts_json?, htn_ui_bridge_url?, htn_state_machine_path?)
UPDATE unified_workflows SET
    name = :name,
    description = :description,
    category = :category,
    tags = :tags,
    setup_steps = :setup_steps,
    verification_steps = :verification_steps,
    agentic_steps = :agentic_steps,
    completion_steps = :completion_steps,
    max_iterations = :max_iterations,
    timeout_seconds = :timeout_seconds,
    provider = :provider,
    model = :model,
    skip_ai_summary = :skip_ai_summary,
    updated_at = NOW(),
    log_source_selection = :log_source_selection,
    prompt_template = :prompt_template,
    context_ids = :context_ids,
    disabled_context_ids = :disabled_context_ids,
    auto_include_contexts = :auto_include_contexts,
    log_watch_enabled = :log_watch_enabled,
    health_check_enabled = :health_check_enabled,
    health_check_urls = :health_check_urls,
    preflight_check_enabled = :preflight_check_enabled,
    enable_sweep = :enable_sweep,
    max_sweep_iterations = :max_sweep_iterations,
    stages = :stages,
    stop_on_failure = :stop_on_failure,
    approval_gate = :approval_gate,
    reflection_mode = :reflection_mode,
    model_overrides = :model_overrides,
    completion_prompts_first = :completion_prompts_first,
    dependency_graph = :dependency_graph,
    cost_annotations = :cost_annotations,
    quality_report = :quality_report,
    acceptance_criteria = :acceptance_criteria,
    constraint_overrides = :constraint_overrides,
    ai_reviewed = :ai_reviewed,
    workflow_architecture = :workflow_architecture,
    strict_cwd = :strict_cwd,
    tool_tags = :tool_tags,
    rollback_policy = :rollback_policy,
    enforce_token_budget = :enforce_token_budget,
    flow_control_json = :flow_control_json,
    phase_timeouts_json = :phase_timeouts_json,
    htn_enabled = :htn_enabled,
    htn_ui_bridge_url = :htn_ui_bridge_url,
    htn_state_machine_path = :htn_state_machine_path,
    -- A row generated from a file on this machine is never sent to web.
    sync_pending = (source_file_path IS NULL AND source_yaml IS NULL)
WHERE id = :id
RETURNING id;

--! delete_unified_workflow
DELETE FROM unified_workflows WHERE id = :id RETURNING id;

--! search_unified_workflows
SELECT id, name, COALESCE(description, '') as description, COALESCE(category, 'general') as category,
       COALESCE(tags, '[]') as tags, COALESCE(setup_steps, '[]') as setup_steps,
       COALESCE(verification_steps, '[]') as verification_steps,
       COALESCE(agentic_steps, '[]') as agentic_steps, COALESCE(completion_steps, '[]') as completion_steps,
       -- 0 at the SQL boundary means "no cap" and is translated to None in
       -- Rust; any positive value is the concrete cap. Clorinde's type
       -- inference wants a non-null i64 here, which is why we use COALESCE
       -- instead of exposing the raw nullable column.
       COALESCE(max_iterations, 0) as max_iterations, COALESCE(provider, '') as provider, COALESCE(model, '') as model,
       skip_ai_summary, created_at, updated_at, COALESCE(log_source_selection, '"default"') as log_source_selection,
       COALESCE(context_ids, '[]') as context_ids, COALESCE(disabled_context_ids, '[]') as disabled_context_ids,
       COALESCE(auto_include_contexts, true) as auto_include_contexts, COALESCE(prompt_template, '') as prompt_template,
       COALESCE(log_watch_enabled, true) as log_watch_enabled, COALESCE(health_check_enabled, true) as health_check_enabled,
       COALESCE(health_check_urls, '[]') as health_check_urls, COALESCE(timeout_seconds, 0) as timeout_seconds,
       COALESCE(preflight_check_enabled, true) as preflight_check_enabled, COALESCE(generated_by_task_run_id, '') as generated_by_task_run_id,
       COALESCE(enable_sweep, false) as enable_sweep, COALESCE(max_sweep_iterations, 5) as max_sweep_iterations,
       COALESCE(stages, '[]') as stages, COALESCE(stop_on_failure, false) as stop_on_failure,
       COALESCE(reflection_mode, true) as reflection_mode, COALESCE(model_overrides, '{}') as model_overrides,
       COALESCE(approval_gate, false) as approval_gate,
       COALESCE(completion_prompts_first, false) as completion_prompts_first,
       COALESCE(is_favorite, false) as is_favorite,
       COALESCE(dependency_graph, '') as dependency_graph, COALESCE(cost_annotations, '') as cost_annotations,
       COALESCE(quality_report, '') as quality_report, COALESCE(acceptance_criteria, '') as acceptance_criteria,
       COALESCE(constraint_overrides, '{}') as constraint_overrides,
       COALESCE(ai_reviewed, true) as ai_reviewed, COALESCE(workflow_architecture, '') as workflow_architecture,
       COALESCE(rollback_policy, '') as rollback_policy,
       COALESCE(strict_cwd, false) as strict_cwd, COALESCE(tool_tags, '[]') as tool_tags,
       COALESCE(enforce_token_budget, false) as enforce_token_budget,
       COALESCE(flow_control_json, '') as flow_control_json, COALESCE(phase_timeouts_json, '') as phase_timeouts_json,
       COALESCE(htn_enabled, false) as htn_enabled, COALESCE(htn_ui_bridge_url, '') as htn_ui_bridge_url, COALESCE(htn_state_machine_path, '') as htn_state_machine_path
FROM unified_workflows
WHERE to_tsvector('english', name || ' ' || COALESCE(description, '')) @@ plainto_tsquery('english', :query)
   OR name ILIKE '%' || :query || '%'
   OR category ILIKE '%' || :query || '%'
ORDER BY is_favorite DESC, updated_at DESC;

--! toggle_favorite
UPDATE unified_workflows
SET is_favorite = NOT is_favorite, updated_at = NOW(),
    sync_pending = (source_file_path IS NULL AND source_yaml IS NULL)
WHERE id = :id
RETURNING is_favorite;

--! get_pending_sync_workflows
SELECT id, name, COALESCE(description, '') as description, COALESCE(category, 'general') as category,
       COALESCE(tags, '[]') as tags, COALESCE(setup_steps, '[]') as setup_steps,
       COALESCE(verification_steps, '[]') as verification_steps,
       COALESCE(agentic_steps, '[]') as agentic_steps, COALESCE(completion_steps, '[]') as completion_steps,
       -- 0 at the SQL boundary means "no cap" and is translated to None in
       -- Rust; any positive value is the concrete cap. Clorinde's type
       -- inference wants a non-null i64 here, which is why we use COALESCE
       -- instead of exposing the raw nullable column.
       COALESCE(max_iterations, 0) as max_iterations, COALESCE(provider, '') as provider, COALESCE(model, '') as model,
       skip_ai_summary, created_at, updated_at, COALESCE(log_source_selection, '"default"') as log_source_selection,
       COALESCE(context_ids, '[]') as context_ids, COALESCE(disabled_context_ids, '[]') as disabled_context_ids,
       COALESCE(auto_include_contexts, true) as auto_include_contexts, COALESCE(prompt_template, '') as prompt_template,
       COALESCE(log_watch_enabled, true) as log_watch_enabled, COALESCE(health_check_enabled, true) as health_check_enabled,
       COALESCE(health_check_urls, '[]') as health_check_urls, COALESCE(timeout_seconds, 0) as timeout_seconds,
       COALESCE(preflight_check_enabled, true) as preflight_check_enabled, COALESCE(generated_by_task_run_id, '') as generated_by_task_run_id,
       COALESCE(enable_sweep, false) as enable_sweep, COALESCE(max_sweep_iterations, 5) as max_sweep_iterations,
       COALESCE(stages, '[]') as stages, COALESCE(stop_on_failure, false) as stop_on_failure,
       COALESCE(reflection_mode, true) as reflection_mode, COALESCE(model_overrides, '{}') as model_overrides,
       COALESCE(approval_gate, false) as approval_gate,
       COALESCE(completion_prompts_first, false) as completion_prompts_first,
       COALESCE(is_favorite, false) as is_favorite,
       COALESCE(dependency_graph, '') as dependency_graph, COALESCE(cost_annotations, '') as cost_annotations,
       COALESCE(quality_report, '') as quality_report, COALESCE(acceptance_criteria, '') as acceptance_criteria,
       COALESCE(constraint_overrides, '{}') as constraint_overrides,
       COALESCE(ai_reviewed, true) as ai_reviewed, COALESCE(workflow_architecture, '') as workflow_architecture,
       COALESCE(rollback_policy, '') as rollback_policy,
       COALESCE(strict_cwd, false) as strict_cwd, COALESCE(tool_tags, '[]') as tool_tags,
       COALESCE(enforce_token_budget, false) as enforce_token_budget,
       COALESCE(flow_control_json, '') as flow_control_json, COALESCE(phase_timeouts_json, '') as phase_timeouts_json,
       COALESCE(htn_enabled, false) as htn_enabled, COALESCE(htn_ui_bridge_url, '') as htn_ui_bridge_url, COALESCE(htn_state_machine_path, '') as htn_state_machine_path
FROM unified_workflows
WHERE sync_pending = true;

--! mark_workflow_pushed
-- The second value covers a database shared with web, where web's write already
-- moved updated_at. Any other value is an edit made while the push was in
-- flight, which stays pending.
UPDATE unified_workflows SET sync_pending = false, updated_at = :web_modified_at
WHERE id = :id AND updated_at IN (:pushed_updated_at, :web_modified_at);

--! mark_workflow_pending
-- updated_at is left alone: it says when the edit was made.
UPDATE unified_workflows SET sync_pending = true WHERE id = :id;

--! mark_workflow_restored
UPDATE unified_workflows SET updated_at = NOW(),
    sync_pending = (source_file_path IS NULL AND source_yaml IS NULL)
WHERE id = :id;

--! list_slash_command_sources
SELECT id, name, COALESCE(source_file_path, '') as source_file_path FROM unified_workflows
WHERE source_file_path IS NOT NULL;

--! upsert_slash_command_workflow (description?, source_content_hash?)
-- Slash-command workflows default to NULL max_iterations (unlimited). The
-- previous hardcoded `1` was the root cause of Improve-All-style workflows
-- failing after a single verification attempt.
INSERT INTO unified_workflows (
    id, name, description, category, setup_steps, agentic_steps, max_iterations,
    source_file_path, source_content_hash
) VALUES (
    :id, :name, :description, 'slash-command', '[]', :agentic_steps, NULL,
    :source_file_path, :source_content_hash
)
ON CONFLICT(id) DO UPDATE SET
    name = EXCLUDED.name,
    description = EXCLUDED.description,
    agentic_steps = EXCLUDED.agentic_steps,
    source_content_hash = EXCLUDED.source_content_hash,
    updated_at = NOW()
RETURNING id;

--! get_workflow_stats
SELECT
    COUNT(*)::bigint as total_runs,
    COUNT(*) FILTER (WHERE status = 'complete')::bigint as success_count,
    COUNT(*) FILTER (WHERE status = 'failed')::bigint as failure_count,
    COALESCE(MAX(created_at), NOW()) as last_run_at,
    COALESCE((SELECT status FROM task_runs WHERE workflow_name = :workflow_name
     ORDER BY created_at DESC LIMIT 1), '') as last_run_status,
    COALESCE(AVG(CASE WHEN completed_at IS NOT NULL
        THEN EXTRACT(EPOCH FROM (completed_at - created_at)) * 1000
        END)::double precision, 0) as avg_duration_ms
FROM task_runs
WHERE workflow_name = :workflow_name;

--! update_slash_command_content (source_content_hash?)
UPDATE unified_workflows SET
    agentic_steps = :agentic_steps,
    source_content_hash = :source_content_hash,
    updated_at = NOW()
WHERE id = :id
RETURNING id;
