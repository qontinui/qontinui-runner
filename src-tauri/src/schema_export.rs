//! Schema Export Module
//!
//! Aggregator over the cross-repo type registry. Most types come from
//! `qontinui-types` (`qontinui-schemas/rust/`); a handful of runner-local
//! payload + relay envelope types are also registered from
//! `crate::tauri_event_payloads` and `crate::relay_envelopes`.
//!
//! Used by the `export_schemas` binary to produce a single JSON object
//! mapping type names to their JSON Schemas for cross-language type
//! generation (TypeScript, Python).
//!
//! Drift between this registry and qontinui-schemas's checked-in TS /
//! Python artifacts is caught by two CI workflows: schemas-side
//! `schema-drift.yml` fires on `rust/src/**` changes; runner-side
//! `qontinui-types-drift.yml` fires on changes to this file (and the
//! three other runner-side schema files).

use schemars::schema_for;
use serde_json::{Map, Value};

// ============================================================================
// Schema-only field helper
// ============================================================================

/// Schema-only stand-in for an `Option<T>` field that is ALWAYS serialized —
/// no `skip_serializing_if`, so `None` goes out as `null`, never as a missing
/// key.
///
/// Used as `#[schemars(with = "crate::schema_export::Nullable<T>")]`. The
/// schemas are exported under schemars' default *deserialize* contract, in
/// which a plain `Option<T>` field is OPTIONAL (`x?: T | null`), because serde
/// accepts it missing on the way in. For a payload the runner EMITS that
/// overstates the uncertainty: the key is always there. This wrapper keeps the
/// nullable schema but is not itself an `Option`, so schemars marks the field
/// required (`x: T | null`) — the shape a consumer actually receives. Serde is
/// untouched; the field stays `Option<T>`.
pub struct Nullable<T>(std::marker::PhantomData<T>);

impl<T: schemars::JsonSchema> schemars::JsonSchema for Nullable<T> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        <Option<T> as schemars::JsonSchema>::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <Option<T> as schemars::JsonSchema>::json_schema(generator)
    }
}

/// Schema-only stand-in for a free `String` field whose KNOWN values are the
/// closed vocabulary `V`, but which is open at runtime — serde accepts and
/// round-trips any string (user rows, imports, community payloads).
///
/// Used as `#[schemars(with = "crate::schema_export::OpenVocab<V>")]`. The
/// schema is `V | string`: the vocabulary stays named and published (so `V`'s
/// own binding is still there to narrow against), while the field's binding
/// admits the foreign values the wire really carries instead of overstating
/// them as impossible. Serde is untouched; the field stays `String`.
pub struct OpenVocab<V>(std::marker::PhantomData<V>);

impl<V: schemars::JsonSchema> schemars::JsonSchema for OpenVocab<V> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("OpenVocab_{}", V::schema_name()).into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "anyOf": [generator.subschema_for::<V>(), { "type": "string" }]
        })
    }
}

// ============================================================================
// Export function
// ============================================================================

/// Export all registered JSON Schemas as a single JSON object.
///
/// Keys are type names, values are full JSON Schema objects.
/// Used by the `export_schemas` binary and the type generation pipeline.
///
/// All types are re-exported from the `qontinui-types` crate
/// (`qontinui-schemas/rust/`). Those types are the source of truth for the
/// TypeScript and Python bindings; we emit schemas via `schema_for!` on the
/// canonical types directly so there is no duplication.
pub fn export_all_schemas() -> Value {
    use qontinui_types::{
        accessibility as qa, agent_commands as qac, agent_text_units as qatu, ai_workflows as qaw,
        app_events as qae, apps as qap, cli_session as qcs, completeness_verdict as qcv,
        config as qcfg, constraints as qc, discovery as qdc, execution as qe, findings as qfn,
        functional_spec as qfs, geometry as qg, git_ops as qgo, helper_task as qht,
        image_slot as qis, ir as qir, journey as qj, mcp_config as qmc, memory as qmem,
        orchestration_config as qoc, priorities_profile as qpp, process_management as qpm,
        projects as qprj, rag as qr, runner as qrn, scheduler as qs, spec_api_events as qsae,
        spec_check as qsc, spec_model as qspm, state_machine as qsm, targets as qt,
        task_run as qtr, terminal as qtm, ticket_system as qts, tree_events as qte,
        ui_bridge as qub, verification as qv, worker_output as qwo, workflow as qw,
        workflow_step as qws,
    };

    // Built via a plain Map instead of `json!` to avoid the
    // `recursion_limit` ceiling that the `json!` macro hits on large
    // object literals.
    let mut m: Map<String, Value> = Map::new();

    macro_rules! add {
        ($name:literal, $ty:ty) => {
            m.insert(
                $name.to_string(),
                serde_json::to_value(schema_for!($ty)).unwrap(),
            );
        };
    }

    // ── qontinui-types: worker_output ──
    add!("WorkerOutput", qwo::WorkerOutput);
    add!("StructuredSignal", qwo::StructuredSignal);
    add!("StructuredFinding", qwo::StructuredFinding);
    add!("StructuredOverride", qwo::StructuredOverride);
    add!("ConfidenceLevel", qwo::ConfidenceLevel);
    add!("AgenticPhaseOutput", qwo::AgenticPhaseOutput);
    add!("AgenticStatus", qwo::AgenticStatus);
    add!("FileChange", qwo::FileChange);
    add!("FindingOutput", qwo::FindingOutput);
    add!("ReflectionFixOutput", qwo::ReflectionFixOutput);
    add!("FlowEvent", qae::FlowEvent);
    add!("AppEvent", qae::AppEvent);
    // Wire-format canvas panel struct carried inside AppEvent::CanvasUpdate's
    // `data.panel` field. Mirrors the runner's `mcp::canvas::StoredPanel`.
    add!("CanvasPanel", qae::CanvasPanel);
    // Typed UI Bridge IPC envelopes. The structs live in
    // `qontinui-schemas/rust/src/app_events.rs` (added by schemas commit
    // `2aca16e feat(events): typed UI Bridge request/response envelopes`)
    // and are serialized live by the runner at
    // `mcp/ui_bridge/request.rs:292` and `mcp/ui_bridge/screenshots.rs:1597`.
    // Registering them here keeps the `.d.ts` bindings already checked in at
    // `qontinui-schemas/ts/src/generated/` matching the runner's regen
    // output — without these, the gen-events-drift hook reports a
    // delete-only diff against the checked-in TS files.
    add!("UiBridgeRequestEnvelope", qae::UiBridgeRequestEnvelope);
    add!("UiBridgeResponseEnvelope", qae::UiBridgeResponseEnvelope);
    // HTTP UI-Bridge surface envelopes (qontinui-web Next.js `/api/ui-bridge/*`
    // proxy). Distinct from the WS/relay `UiBridgeResponseEnvelope` above —
    // these lack `requestId`/`type`/`timestamp` and model the proxy's
    // structured 503 error body + the SDK's `/health` success body. They are
    // the source-of-truth for the Spec-CI `conforms_to` C1 checks on
    // qontinui-web's `ui-bridge-states` page spec. The nested `*HealthData` /
    // `*HealthAppInfo` structs are registered as top-level types so they get
    // their own per-type TS / Python files (same pattern as `CanvasPanel`).
    // See the doc comments in `qontinui-schemas/rust/src/app_events.rs`.
    add!("UiBridgeHttpErrorEnvelope", qae::UiBridgeHttpErrorEnvelope);
    add!(
        "UiBridgeHttpHealthEnvelope",
        qae::UiBridgeHttpHealthEnvelope
    );
    add!("UiBridgeHttpHealthData", qae::UiBridgeHttpHealthData);
    add!("UiBridgeHttpHealthAppInfo", qae::UiBridgeHttpHealthAppInfo);

    // ── qontinui-types: ai_workflows ──
    add!("ExecutionStep", qaw::ExecutionStep);
    add!("AiWorkflow", qaw::AiWorkflow);

    // ── qontinui-types: constraints ──
    add!("ConstraintSeverity", qc::ConstraintSeverity);
    add!("ConstraintCheck", qc::ConstraintCheck);
    add!("Constraint", qc::Constraint);
    add!("ConstraintResult", qc::ConstraintResult);
    add!("ConstraintViolation", qc::ConstraintViolation);
    add!("ResourceLimits", qc::ResourceLimits);
    add!("ConstraintProposal", qc::ConstraintProposal);
    add!("NewConstraintProposal", qc::NewConstraintProposal);
    add!("BuiltinOverrideProposal", qc::BuiltinOverrideProposal);
    add!("ValidateConfigRequest", qc::ValidateConfigRequest);
    add!("ValidateConfigResponse", qc::ValidateConfigResponse);
    add!("ReadConfigResponse", qc::ReadConfigResponse);
    add!("WriteConfigRequest", qc::WriteConfigRequest);
    add!("WriteConfigResponse", qc::WriteConfigResponse);

    // ── qontinui-types: scheduler ──
    add!("ScheduleExpression", qs::ScheduleExpression);
    add!("ConditionScheduleConfig", qs::ConditionScheduleConfig);
    add!("IdleCondition", qs::IdleCondition);
    add!("RepositoryWatch", qs::RepositoryWatch);
    add!(
        "RepositoryInactiveCondition",
        qs::RepositoryInactiveCondition
    );
    add!("ProbeCondition", qs::ProbeCondition);
    add!("ScheduleConditions", qs::ScheduleConditions);
    add!("ConditionStatus", qs::ConditionStatus);
    add!("ScheduledTaskType", qs::ScheduledTaskType);
    add!("ScheduledTaskStatus", qs::ScheduledTaskStatus);
    add!("TaskExecutionRecord", qs::TaskExecutionRecord);
    add!("ScheduledTask", qs::ScheduledTask);
    // Phase A (scheduler reliability) types: explicit top-level entries so
    // they get their own per-type TS / Python files (rather than being
    // inlined as anonymous defs inside ScheduledTask / ScheduledTaskType).
    add!("CatchUpPolicy", qs::CatchUpPolicy);
    add!("McpConnectionRef", qs::McpConnectionRef);
    add!("CommandOutput", qs::CommandOutput);
    add!("SchedulerSettings", qs::SchedulerSettings);
    add!("SchedulerStatus", qs::SchedulerStatus);
    add!("NextTaskInfo", qs::NextTaskInfo);
    add!("CreateScheduledTaskRequest", qs::CreateScheduledTaskRequest);
    add!("UpdateScheduledTaskRequest", qs::UpdateScheduledTaskRequest);
    // Recurring agents declared in coord and reconciled by the runner (plan
    // 2026-10-29-recurring-agents-declared-in-coord-reconciled-by-runner,
    // qontinui-schemas#276 / #283): the managed key a ScheduledTask carries,
    // and the wire types of coord's device read and the status report.
    add!("ManagedBy", qs::ManagedBy);
    add!("RecurringAgentDispatchRole", qs::RecurringAgentDispatchRole);
    add!("RecurringAgentOs", qs::RecurringAgentOs);
    add!("RecurringAgentTarget", qs::RecurringAgentTarget);
    add!(
        "RecurringAgentExcludedValue",
        qs::RecurringAgentExcludedValue
    );
    add!("RecurringAgentParamKind", qs::RecurringAgentParamKind);
    add!("RecurringAgentParamDef", qs::RecurringAgentParamDef);
    add!("RecurringAgentParamSchema", qs::RecurringAgentParamSchema);
    add!("RecurringAgentSpec", qs::RecurringAgentSpec);
    add!("RecurringAgentState", qs::RecurringAgentState);
    add!("RecurringAgentOverride", qs::RecurringAgentOverride);
    add!("RecurringAgentStatus", qs::RecurringAgentStatus);
    add!("RecurringAgentStatusReport", qs::RecurringAgentStatusReport);

    // ── qontinui-types: workflow frame ──
    add!("RoutingRule", qw::RoutingRule);
    add!("ModelOverrideConfig", qw::ModelOverrideConfig);
    add!("LogSourceSelection", qw::LogSourceSelection);
    add!("HealthCheckUrl", qw::HealthCheckUrl);
    add!("WorkflowArchitecture", qw::WorkflowArchitecture);
    add!("StageCondition", qw::StageCondition);
    add!("RetryPolicy", qw::RetryPolicy);
    add!("StageOutput", qw::StageOutput);
    add!("StageInput", qw::StageInput);
    add!("WorkflowStage", qw::WorkflowStage);
    add!("UnifiedWorkflow", qw::UnifiedWorkflow);

    // ── qontinui-types: workflow_step (canonical 4-variant step DTOs) ──
    // `CanonicalStep` is the strict 4-variant discriminated union.
    // `UnifiedStep` is the canonical-first, Value-fallback wrapper used for
    // payloads that may include runner-specific step types.
    add!("CanonicalStep", qws::CanonicalStep);
    add!("UnifiedStep", qws::UnifiedStep);
    add!("CommandStep", qws::CommandStep);
    add!("PromptStep", qws::PromptStep);
    add!("UiBridgeStep", qws::UiBridgeStep);
    add!("WorkflowStep", qws::WorkflowStep);
    add!("BaseStepFields", qws::BaseStepFields);
    add!("RetrySpec", qws::RetrySpec);
    add!("HttpMethod", qws::HttpMethod);
    add!("ApiContentType", qws::ApiContentType);
    add!("ApiAssertion", qws::ApiAssertion);
    add!("ApiAssertionType", qws::ApiAssertionType);
    add!("ApiAssertionOperator", qws::ApiAssertionOperator);
    add!("ApiVariableExtraction", qws::ApiVariableExtraction);
    add!("TestType", qws::TestType);
    add!("PlaywrightExecutionMode", qws::PlaywrightExecutionMode);
    add!("CheckType", qws::CheckType);
    add!("CommandMode", qws::CommandMode);
    add!("UiBridgeAction", qws::UiBridgeAction);
    add!(
        "UiBridgeComponentActionTarget",
        qws::UiBridgeComponentActionTarget
    );
    add!("UiBridgeAssertType", qws::UiBridgeAssertType);
    add!("UiBridgeComparisonMode", qws::UiBridgeComparisonMode);
    add!("UiBridgeSeverity", qws::UiBridgeSeverity);
    add!("VerificationCategoryKind", qws::VerificationCategoryKind);
    add!("CommandStepPhase", qws::CommandStepPhase);
    add!("PromptStepPhase", qws::PromptStepPhase);
    add!("UiBridgeStepPhase", qws::UiBridgeStepPhase);
    add!("WorkflowStepPhase", qws::WorkflowStepPhase);

    // ── qontinui-types: FullRunnerStep (all 20 handler-registered variants) ──
    add!("FullRunnerStep", qws::FullRunnerStep);
    add!("CodeExecutionStep", qws::CodeExecutionStep);
    add!("ExecutePlaybookStep", qws::ExecutePlaybookStep);
    add!("A11yAction", qws::A11yAction);
    add!("NativeAccessibilityStep", qws::NativeAccessibilityStep);
    add!("RestartProcessStep", qws::RestartProcessStep);
    add!("SaveWorkflowArtifactStep", qws::SaveWorkflowArtifactStep);
    add!("WorkflowFixupMode", qws::WorkflowFixupMode);
    add!("WorkflowFixupStep", qws::WorkflowFixupStep);
    add!("UiBridgeDesignAuditStep", qws::UiBridgeDesignAuditStep);
    add!("VisualAssertionType", qws::VisualAssertionType);
    add!(
        "UiBridgeVisualAssertionStep",
        qws::UiBridgeVisualAssertionStep
    );
    add!("VgaActionKind", qws::VgaActionKind);
    add!("VgaAction", qws::VgaAction);
    add!("VgaAutomateStep", qws::VgaAutomateStep);
    add!("WorkflowRefStep", qws::WorkflowRefStep);
    add!("DagCancelStep", qws::DagCancelStep);
    add!("DagApprovalStep", qws::DagApprovalStep);
    add!("DagLoopStep", qws::DagLoopStep);
    add!("SpecCheckStep", qws::SpecCheckStep);
    add!("WrapperActionStep", qws::WrapperActionStep);
    add!("EffectCheckStep", qws::EffectCheckStep);

    // ── qontinui-types: geometry ──
    add!("CoordinateSystem", qg::CoordinateSystem);
    add!("Coordinates", qg::Coordinates);
    add!("Region", qg::Region);
    add!("MonitorPosition", qg::MonitorPosition);
    add!("Monitor", qg::Monitor);
    add!("VirtualDesktop", qg::VirtualDesktop);

    // ── qontinui-types: ir (Spec API IR + Legacy wire types) ──
    add!("IrPageSpec", qir::IrPageSpec);
    add!("IrElementCriteria", qir::IrElementCriteria);
    add!("IrProvenance", qir::IrProvenance);
    add!("ProposalStatus", qir::ProposalStatus);
    add!("IrMetadata", qir::IrMetadata);
    add!("IrCrossRef", qir::IrCrossRef);
    add!("IrWaitSpec", qir::IrWaitSpec);
    add!("IrTransitionAction", qir::IrTransitionAction);
    add!("IrStateCondition", qir::IrStateCondition);
    add!("IrState", qir::IrState);
    add!("IrTransition", qir::IrTransition);
    add!("IrAssertionTarget", qir::IrAssertionTarget);
    add!("IrAssertion", qir::IrAssertion);
    add!("IrGroup", qir::IrGroup);
    add!("LegacyAssertionTarget", qir::LegacyAssertionTarget);
    add!("LegacyAssertion", qir::LegacyAssertion);
    add!("LegacyGroup", qir::LegacyGroup);
    add!("LegacyProcessStep", qir::LegacyProcessStep);
    add!("LegacyTransition", qir::LegacyTransition);
    add!("LegacyStateMachineState", qir::LegacyStateMachineState);
    add!("LegacyStateMachine", qir::LegacyStateMachine);
    add!("LegacySpec", qir::LegacySpec);

    // ── qontinui-types: tree_events ──
    add!("NodeType", qte::NodeType);
    add!("NodeStatus", qte::NodeStatus);
    add!("TreeEventType", qte::TreeEventType);
    add!("ActionType", qte::ActionType);
    add!("MatchLocation", qte::MatchLocation);
    add!("TopMatch", qte::TopMatch);
    add!("RuntimeData", qte::RuntimeData);
    add!("StateContext", qte::StateContext);
    add!("TimingInfo", qte::TimingInfo);
    add!("Outcome", qte::Outcome);
    add!("NodeMetadata", qte::NodeMetadata);
    add!("TreeNode", qte::TreeNode);
    add!("PathElement", qte::PathElement);
    add!("TreeEvent", qte::TreeEvent);
    add!("DisplayNode", qte::DisplayNode);
    add!("TreeEventCreate", qte::TreeEventCreate);
    add!("TreeEventResponse", qte::TreeEventResponse);
    add!("TreeEventListResponse", qte::TreeEventListResponse);
    add!("ExecutionTreeResponse", qte::ExecutionTreeResponse);

    // ── qontinui-types: config (AI context + workflow category) ──
    add!("ContextAutoInclude", qcfg::ContextAutoInclude);
    add!("Context", qcfg::Context);
    add!("Category", qcfg::Category);

    // ── qontinui-types: accessibility ──
    add!("AccessibilityRole", qa::AccessibilityRole);
    add!("AccessibilityBackend", qa::AccessibilityBackend);
    add!("AccessibilityState", qa::AccessibilityState);
    add!("AccessibilityBounds", qa::AccessibilityBounds);
    add!("AccessibilityNode", qa::AccessibilityNode);
    add!("AccessibilitySnapshot", qa::AccessibilitySnapshot);
    add!("AccessibilitySelector", qa::AccessibilitySelector);
    add!("RoleCriterion", qa::RoleCriterion);

    // ── qontinui-types: targets (action-target discriminated union) ──
    add!("SearchStrategy", qt::SearchStrategy);
    add!("MatchMethod", qt::MatchMethod);
    add!("PollingConfig", qt::PollingConfig);
    add!("PatternOptions", qt::PatternOptions);
    add!("MatchAdjustment", qt::MatchAdjustment);
    add!("SearchOptions", qt::SearchOptions);
    add!("OcrEngine", qt::OcrEngine);
    add!("TextMatchType", qt::TextMatchType);
    add!("TextSearchOptions", qt::TextSearchOptions);
    add!("AccessibilityRoleCriterion", qt::AccessibilityRoleCriterion);
    add!("TargetConfig", qt::TargetConfig);

    // ── qontinui-types: rag (RAG dashboard + embedding sync) ──
    add!("JobStatus", qr::JobStatus);
    add!("RagProcessingStatus", qr::RagProcessingStatus);
    add!(
        "ComputeTextEmbeddingRequest",
        qr::ComputeTextEmbeddingRequest
    );
    add!(
        "ComputeTextEmbeddingResponse",
        qr::ComputeTextEmbeddingResponse
    );
    add!("ComputeEmbeddingRequest", qr::ComputeEmbeddingRequest);
    add!("ComputeEmbeddingResponse", qr::ComputeEmbeddingResponse);
    add!(
        "BatchComputeEmbeddingRequest",
        qr::BatchComputeEmbeddingRequest
    );
    add!("BatchEmbeddingResult", qr::BatchEmbeddingResult);
    add!(
        "BatchComputeEmbeddingResponse",
        qr::BatchComputeEmbeddingResponse
    );
    add!("EmbeddingResultItem", qr::EmbeddingResultItem);
    add!("EmbeddingResultsRequest", qr::EmbeddingResultsRequest);
    add!("EmbeddingResultsResponse", qr::EmbeddingResultsResponse);
    add!("RagProgressEvent", qr::RagProgressEvent);
    add!("RagCompletionEvent", qr::RagCompletionEvent);
    add!("JobSummary", qr::JobSummary);
    add!("RAGDashboardStats", qr::RAGDashboardStats);
    add!("EmbeddingItem", qr::EmbeddingItem);
    add!("EmbeddingListResponse", qr::EmbeddingListResponse);
    add!("JobItem", qr::JobItem);
    add!("JobListResponse", qr::JobListResponse);
    add!("SemanticSearchRequest", qr::SemanticSearchRequest);
    add!("SearchResultItem", qr::SearchResultItem);
    add!("SemanticSearchResponse", qr::SemanticSearchResponse);
    add!("StateFilterItem", qr::StateFilterItem);
    add!("StatesResponse", qr::StatesResponse);

    // ── qontinui-types: orchestration_config ──
    add!("OlConfig", qoc::OlConfig);
    add!("CreateOlConfigRequest", qoc::CreateOlConfigRequest);
    add!("UpdateOlConfigRequest", qoc::UpdateOlConfigRequest);
    add!("StallDetectorConfig", qoc::StallDetectorConfig);
    add!("SummarizationConfig", qoc::SummarizationConfig);
    add!("DecomposerConfig", qoc::DecomposerConfig);
    add!("OrchestrationLoopConfig", qoc::OrchestrationLoopConfig);
    add!("PipelineConfig", qoc::PipelineConfig);
    add!("BuildPhaseConfig", qoc::BuildPhaseConfig);
    add!("ImplementFixesConfig", qoc::ImplementFixesConfig);
    add!("DiagnosePhaseConfig", qoc::DiagnosePhaseConfig);
    add!("RootCauseCategory", qoc::RootCauseCategory);
    add!("DiagnosticResult", qoc::DiagnosticResult);
    add!("ExitStrategy", qoc::ExitStrategy);
    add!("BetweenIterations", qoc::BetweenIterations);
    add!("LoopPhase", qoc::LoopPhase);
    add!("OrchestrationLoopStatus", qoc::OrchestrationLoopStatus);
    add!("IterationResult", qoc::IterationResult);
    add!("ExitCheckResult", qoc::ExitCheckResult);
    add!("MultiLoopConfig", qoc::MultiLoopConfig);
    add!("MultiLoopEntry", qoc::MultiLoopEntry);
    add!("MultiLoopStatus", qoc::MultiLoopStatus);
    add!("LoopInstanceStatus", qoc::LoopInstanceStatus);

    // ── qontinui-types: process_management ──
    add!("ParserType", qpm::ParserType);
    add!("ProcessState", qpm::ProcessState);
    add!("OutputStream", qpm::OutputStream);
    add!("OutputLine", qpm::OutputLine);
    add!("ProcessConfig", qpm::ProcessConfig);
    add!("ProcessStatus", qpm::ProcessStatus);

    // ── qontinui-types: projects (Projects dashboard) ──
    add!("SavedProject", qprj::SavedProject);
    add!("ProjectSnapshot", qprj::ProjectSnapshot);
    add!("ProcessStatusLite", qprj::ProcessStatusLite);
    add!("SessionSource", qprj::SessionSource);
    add!("SessionLite", qprj::SessionLite);
    add!("GitCommitLite", qprj::GitCommitLite);
    add!("GitLite", qprj::GitLite);
    add!("PendingQuestion", qprj::PendingQuestion);
    add!("HealthLevel", qprj::HealthLevel);
    add!("HealthLite", qprj::HealthLite);

    // ── qontinui-types: findings ──
    add!("FindingCategory", qfn::FindingCategory);
    add!("FindingSeverity", qfn::FindingSeverity);
    add!("FindingStatus", qfn::FindingStatus);
    add!("FindingActionType", qfn::FindingActionType);
    add!("FindingCodeContext", qfn::FindingCodeContext);
    add!("FindingUserInput", qfn::FindingUserInput);
    add!("FindingCreate", qfn::FindingCreate);
    add!("FindingBatchCreate", qfn::FindingBatchCreate);
    add!("FindingUpdate", qfn::FindingUpdate);
    add!("FindingDetail", qfn::FindingDetail);
    add!("FindingListResponse", qfn::FindingListResponse);
    add!("FindingSummary", qfn::FindingSummary);

    // ── qontinui-types: discovery ──
    add!("DiscoverySourceType", qdc::DiscoverySourceType);
    add!("TransitionTriggerType", qdc::TransitionTriggerType);
    add!("DiscoveryBoundingBox", qdc::DiscoveryBoundingBox);
    add!(
        "DiscoveryTransitionTrigger",
        qdc::DiscoveryTransitionTrigger
    );
    add!("DiscoveredStateImage", qdc::DiscoveredStateImage);
    add!("DiscoveredState", qdc::DiscoveredState);
    add!("DiscoveredTransition", qdc::DiscoveredTransition);
    add!("StateDiscoveryResult", qdc::StateDiscoveryResult);
    add!(
        "StateDiscoveryResultSummary",
        qdc::StateDiscoveryResultSummary
    );
    add!(
        "StateDiscoveryResultListResponse",
        qdc::StateDiscoveryResultListResponse
    );
    add!(
        "StateDiscoveryResultCreate",
        qdc::StateDiscoveryResultCreate
    );
    add!(
        "StateDiscoveryResultUpdate",
        qdc::StateDiscoveryResultUpdate
    );
    add!("StateMachineExport", qdc::StateMachineExport);
    add!("StateMachineImport", qdc::StateMachineImport);

    // ── qontinui-types: task_run (Session 4b path A) ──
    add!("TaskRunStatus", qtr::TaskRunStatus);
    add!("TaskType", qtr::TaskType);
    add!("TaskRun", qtr::TaskRun);
    add!("TaskRunBackend", qtr::TaskRunBackend);
    add!("TaskRunSession", qtr::TaskRunSession);
    add!("TaskRunFindingCategory", qtr::TaskRunFindingCategory);
    add!("TaskRunFindingSeverity", qtr::TaskRunFindingSeverity);
    add!("TaskRunFindingStatus", qtr::TaskRunFindingStatus);
    add!("TaskRunFindingActionType", qtr::TaskRunFindingActionType);
    add!("TaskRunFinding", qtr::TaskRunFinding);
    add!("TaskRunFindingSummary", qtr::TaskRunFindingSummary);
    add!("TaskRunBackendDetail", qtr::TaskRunBackendDetail);
    add!("TaskRunCreate", qtr::TaskRunCreate);
    add!("TaskRunUpdate", qtr::TaskRunUpdate);
    add!("TaskRunFindingCreate", qtr::TaskRunFindingCreate);
    add!("TaskRunFindingUpdate", qtr::TaskRunFindingUpdate);
    add!("RunPromptResponseData", qtr::RunPromptResponseData);
    add!("RunPromptResponse", qtr::RunPromptResponse);
    add!("RunPromptRequest", qtr::RunPromptRequest);
    add!("CreateTaskRunRequest", qtr::CreateTaskRunRequest);
    add!("TaskRunFilters", qtr::TaskRunFilters);
    add!("TaskRunFindingFilters", qtr::TaskRunFindingFilters);
    add!("Pagination", qtr::Pagination);
    add!("TaskRunListResponse", qtr::TaskRunListResponse);
    add!(
        "TaskRunFindingsListResponse",
        qtr::TaskRunFindingsListResponse
    );
    add!("FindingsSummary", qtr::FindingsSummary);
    add!("CheckIssueDetail", qtr::CheckIssueDetail);
    add!("IndividualCheckResult", qtr::IndividualCheckResult);
    add!("VerificationStepDetails", qtr::VerificationStepDetails);
    add!("StepExecutionConfig", qtr::StepExecutionConfig);
    add!("VerificationStepResult", qtr::VerificationStepResult);
    add!("GateEvaluationResult", qtr::GateEvaluationResult);
    add!("VerificationPhaseResult", qtr::VerificationPhaseResult);
    add!(
        "VerificationResultResponse",
        qtr::VerificationResultResponse
    );
    add!(
        "VerificationResultsListResponse",
        qtr::VerificationResultsListResponse
    );

    // ── qontinui-types: mcp_config ──
    add!("McpTransport", qmc::McpTransport);
    add!("StdioConfig", qmc::StdioConfig);
    add!("HttpConfig", qmc::HttpConfig);
    add!("McpServerConfig", qmc::McpServerConfig);
    add!("McpToolInputSchema", qmc::McpToolInputSchema);
    add!("McpToolInfo", qmc::McpToolInfo);
    add!("McpServerStatus", qmc::McpServerStatus);
    add!("CreateMcpServerInput", qmc::CreateMcpServerInput);
    add!("UpdateMcpServerInput", qmc::UpdateMcpServerInput);
    add!("McpToolCallResult", qmc::McpToolCallResult);
    add!("CreateMcpCallInput", qmc::CreateMcpCallInput);
    add!("McpCallRecord", qmc::McpCallRecord);
    add!("McpCallsResult", qmc::McpCallsResult);

    // ── qontinui-types: terminal ──
    add!("TerminalInfo", qtm::TerminalInfo);
    add!("TerminalOutputEvent", qtm::TerminalOutputEvent);
    add!("TerminalExitEvent", qtm::TerminalExitEvent);
    add!("TerminalLayout", qtm::TerminalLayout);
    add!("TerminalLayoutRunner", qtm::TerminalLayoutRunner);
    add!("TerminalLayoutPage", qtm::TerminalLayoutPage);
    add!("TerminalLayoutSession", qtm::TerminalLayoutSession);

    // ── qontinui-types: cli_session ──
    // The per-CLI profile manifest (served by `GET /terminals/cli-profiles` and
    // the `terminal_cli_profiles` Tauri command), the session-failure taxonomy,
    // and the tri-state both use. Their nested fact enums are inlined per type;
    // `CapabilityState` is top-level because the runner's `model_catalog`
    // shares it.
    add!("CapabilityState", qcs::CapabilityState);
    add!("CliProfile", qcs::CliProfile);
    add!("SessionFailure", qcs::SessionFailure);

    // ── runner-local: findings (Tauri `finding_detected` / `finding_resolved`
    // payloads). Distinct from `qontinui_types::verification::Finding`
    // (different shape: `confidence`, `findingType`, `evidence`). Registered
    // under `Runner*` titles so both schemas coexist in the registry. The
    // canonical structs live in `crate::tauri_event_payloads` so the schema
    // export pipeline (here, in the lib) and the binary's `findings::types`
    // module share one source of truth. ──
    use crate::tauri_event_payloads as tep;
    add!("RunnerFinding", tep::Finding);
    add!("RunnerFindingCodeContext", tep::FindingCodeContext);
    add!("RunnerFindingUserInput", tep::FindingUserInput);

    // ── runner-local: dev-only seed-finding payload (`dev:seed-finding`
    // Tauri event from `commands::dev_findings`). Schema lives in
    // `tauri_event_payloads` to be visible to this lib-side aggregator. ──
    add!("DevSeedFindingPayload", tep::DevSeedFindingPayload);

    // ── qontinui-types: ticket_system ──
    add!("TicketSource", qts::TicketSource);
    add!("TicketState", qts::TicketState);
    add!("Ticket", qts::Ticket);
    add!("TicketComment", qts::TicketComment);
    add!("TicketProviderConfig", qts::TicketProviderConfig);

    // ── qontinui-types: execution (Session 4c tiers 1+2) ──
    // `ActionType` and `MatchLocation` also exist in tree_events; register
    // the execution-domain versions under prefixed names so both can coexist
    // in the shared schema registry.  TS re-exports them under the local
    // names via `export type { ExecutionActionType as ActionType }`.
    add!("RunType", qe::RunType);
    add!("RunStatus", qe::RunStatus);
    add!("ActionStatus", qe::ActionStatus);
    add!("ExecutionActionType", qe::ActionType);
    add!("ErrorType", qe::ErrorType);
    add!("IssueSeverity", qe::IssueSeverity);
    add!("ScreenshotType", qe::ScreenshotType);
    add!("RunnerMetadata", qe::RunnerMetadata);
    add!("WorkflowMetadata", qe::WorkflowMetadata);
    add!("ExecutionStats", qe::ExecutionStats);
    add!("CoverageData", qe::CoverageData);
    add!("LLMMetrics", qe::LLMMetrics);
    add!("ExecutionRunCreate", qe::ExecutionRunCreate);
    add!("ExecutionRunResponse", qe::ExecutionRunResponse);
    add!("ExecutionMatchLocation", qe::MatchLocation);
    add!("ActionExecutionCreate", qe::ActionExecutionCreate);
    add!("ActionExecutionResponse", qe::ActionExecutionResponse);
    add!("ScreenshotAnnotationShape", qe::ScreenshotAnnotationShape);
    add!("ScreenshotAnnotation", qe::ScreenshotAnnotation);
    add!("ExecutionScreenshotCreate", qe::ExecutionScreenshotCreate);
    add!(
        "ExecutionScreenshotResponse",
        qe::ExecutionScreenshotResponse
    );
    add!("ExecutionIssueCreate", qe::ExecutionIssueCreate);
    add!("ExecutionIssueResponse", qe::ExecutionIssueResponse);
    add!("ExecutionRunComplete", qe::ExecutionRunComplete);
    add!(
        "ExecutionRunCompleteResponse",
        qe::ExecutionRunCompleteResponse
    );
    // Additional types ported from api/execution.py.
    add!("IssueStatus", qe::IssueStatus);
    add!("IssueType", qe::IssueType);
    add!("IssueSource", qe::IssueSource);
    add!("ActionExecutionBatch", qe::ActionExecutionBatch);
    add!(
        "ActionExecutionBatchResponse",
        qe::ActionExecutionBatchResponse
    );
    add!("ExecutionIssueBatch", qe::ExecutionIssueBatch);
    add!(
        "ExecutionIssueBatchResponse",
        qe::ExecutionIssueBatchResponse
    );
    add!("ExecutionIssueUpdate", qe::ExecutionIssueUpdate);
    add!("VisualComparisonResult", qe::VisualComparisonResult);
    add!("ExecutionRunDetail", qe::ExecutionRunDetail);
    add!("ExecutionIssueDetail", qe::ExecutionIssueDetail);
    add!("ExecutionRunListResponse", qe::ExecutionRunListResponse);
    add!(
        "ActionExecutionListResponse",
        qe::ActionExecutionListResponse
    );
    add!("ExecutionIssueListResponse", qe::ExecutionIssueListResponse);
    add!("ActionReliabilityStats", qe::ActionReliabilityStats);
    add!("ExecutionTrendDataPoint", qe::ExecutionTrendDataPoint);
    add!("ExecutionTrendResponse", qe::ExecutionTrendResponse);
    add!("ModelCostBreakdown", qe::ModelCostBreakdown);
    add!("LLMCostSummary", qe::LLMCostSummary);
    add!("CostTrendDataPoint", qe::CostTrendDataPoint);
    add!("CostTrendResponse", qe::CostTrendResponse);

    // ── qontinui-types: state_machine (Session 4d) ──
    add!("StandardActionType", qsm::StandardActionType);
    add!("Point", qsm::Point);
    add!("ScrollDirection", qsm::ScrollDirection);
    add!("MouseButton", qsm::MouseButton);
    add!("TransitionActionValue", qsm::TransitionActionValue);
    add!("TransitionAction", qsm::TransitionAction);
    add!("DomainKnowledge", qsm::DomainKnowledge);
    add!("StateMachineConfig", qsm::StateMachineConfig);
    add!("StateMachineConfigCreate", qsm::StateMachineConfigCreate);
    add!("StateMachineConfigUpdate", qsm::StateMachineConfigUpdate);
    add!("StateMachineConfigFull", qsm::StateMachineConfigFull);
    add!("StateMachineState", qsm::StateMachineState);
    add!("StateMachineStateCreate", qsm::StateMachineStateCreate);
    add!("StateMachineStateUpdate", qsm::StateMachineStateUpdate);
    add!("StateMachineTransition", qsm::StateMachineTransition);
    add!(
        "StateMachineTransitionCreate",
        qsm::StateMachineTransitionCreate
    );
    add!(
        "StateMachineTransitionUpdate",
        qsm::StateMachineTransitionUpdate
    );
    add!("PathfindingRequest", qsm::PathfindingRequest);
    add!("PathfindingStep", qsm::PathfindingStep);
    add!("PathfindingResult", qsm::PathfindingResult);
    add!("TransitionExecutionResult", qsm::TransitionExecutionResult);
    add!("NavigationResult", qsm::NavigationResult);
    add!("TransitionInfo", qsm::TransitionInfo);
    add!(
        "AvailableTransitionsResult",
        qsm::AvailableTransitionsResult
    );
    add!("ActiveStatesResult", qsm::ActiveStatesResult);
    add!("InitialStatesSource", qsm::InitialStatesSource);
    add!("InitialStateRef", qsm::InitialStateRef);
    add!("ResolvedInitialStates", qsm::ResolvedInitialStates);
    add!(
        "ResolvedInitialStatesResult",
        qsm::ResolvedInitialStatesResult
    );
    add!("DiscoveryStrategy", qsm::DiscoveryStrategy);
    add!("StateNodeData", qsm::StateNodeData);
    add!("TransitionEdgeData", qsm::TransitionEdgeData);
    add!("StateMachineExportFormat", qsm::StateMachineExportFormat);

    // ── qontinui-types: verification ──
    add!("SuccessCriterion", qv::SuccessCriterion);
    add!("CriterionType", qv::CriterionType);
    add!("VerificationMethod", qv::VerificationMethod);
    add!("VerificationPlan", qv::VerificationPlan);
    add!("WorkerDomain", qv::WorkerDomain);
    add!("DomainAssignment", qv::DomainAssignment);
    add!("WorkerStatus", qv::WorkerStatus);
    add!("WorkerInstance", qv::WorkerInstance);
    add!("WorkerSignal", qv::WorkerSignal);
    add!("Finding", qv::Finding);
    add!("Confidence", qv::Confidence);
    add!("CriterionOverride", qv::CriterionOverride);
    add!("OverrideCollection", qv::OverrideCollection);
    add!("StageTransition", qv::StageTransition);

    // ── qontinui-types: spec_check (Plan 01 foundation) ──
    // `Confidence` collides with `qv::Confidence` (registered above) so the
    // spec-check variant is registered as `SpecCheckConfidence`. Downstream
    // Rust consumers use `qontinui_types::spec_check::Confidence`
    // directly; the generated TS / Python bindings emit
    // `SpecCheckConfidence` as the type name.
    // Step 1 — result + fingerprint + validation types (16)
    add!("SpecCheckResult", qsc::SpecCheckResult);
    add!("SpecCheckSummary", qsc::SpecCheckSummary);
    add!("RecommendedState", qsc::RecommendedState);
    add!("MatchOutcome", qsc::MatchOutcome);
    add!("SpecCheckConfidence", qsc::Confidence);
    add!("StateMatchResult", qsc::StateMatchResult);
    add!("AssertionResult", qsc::AssertionResult);
    // Renamed from `AssertionOutcome` (plan
    // 2026-11-06-no-verification-instrument-reads-an-absence-as-a-pass D4) so
    // the generated `AssertionOutcome` name is the shared three-state enum
    // registered from `qontinui_types::outcome` below.
    add!("SpecAssertionVerdict", qsc::SpecAssertionVerdict);
    add!("MatchedElement", qsc::MatchedElement);
    add!("AssertionMiss", qsc::AssertionMiss);
    add!("CandidateMiss", qsc::CandidateMiss);
    add!("FieldDiff", qsc::FieldDiff);
    add!("MissReason", qsc::MissReason);
    add!("AssertionSeverityCounts", qsc::AssertionSeverityCounts);
    add!("BridgeFingerprint", qsc::BridgeFingerprint);
    add!("SpecValidation", qsc::SpecValidation);
    // Step 2 — policy + step-config types (8)
    add!("SpecCheckStepConfig", qsc::SpecCheckStepConfig);
    add!("SpecCheckPolicy", qsc::SpecCheckPolicy);
    add!("PolicyConjunct", qsc::PolicyConjunct);
    add!("AssertionScope", qsc::AssertionScope);
    add!("ConjunctRule", qsc::ConjunctRule);
    add!("PolicyEvaluation", qsc::PolicyEvaluation);
    add!("ConjunctEvaluation", qsc::ConjunctEvaluation);
    add!("PolicyStatus", qsc::PolicyStatus);

    // ── qontinui-types: functional_spec / priorities_profile / completeness_verdict
    // (functional-spec-contract keystone — 2026-06-13-functional-spec-contract.md).
    // Three frozen v0 artifacts: the backend-agnostic Functional Spec (Artifact 1),
    // the Priorities Profile (Artifact 3), and the Completeness Rubric/Verdict
    // (Artifact 2). The spec's ui_states/navigation reuse qir::{IrState, IrTransition}
    // (registered above), and CompletenessVerdict embeds qsc::SpecCheckResult for the
    // UI dimension — those nested types are NOT re-registered here. `SpecProvenance`
    // is named distinctly so it does not collide with the two existing `Confidence`
    // titles. ──
    // Artifact 1 — Functional Spec (13)
    add!("FunctionalSpec", qfs::FunctionalSpec);
    add!("SpecTarget", qfs::SpecTarget);
    add!("SpecProvenance", qfs::SpecProvenance);
    add!("Entity", qfs::Entity);
    add!("EntityField", qfs::EntityField);
    add!("Relationship", qfs::Relationship);
    add!("Operation", qfs::Operation);
    add!("OperationInput", qfs::OperationInput);
    add!("ValidationRule", qfs::ValidationRule);
    add!("OperationEffect", qfs::OperationEffect);
    add!("AuthModel", qfs::AuthModel);
    add!("AuthRole", qfs::AuthRole);
    add!("AssumptionEntry", qfs::AssumptionEntry);
    // Artifact 3 — Priorities Profile (5)
    add!("Profile", qpp::Profile);
    add!("BackendProfile", qpp::BackendProfile);
    add!("ApiStyle", qpp::ApiStyle);
    add!("ArchitectureProfile", qpp::ArchitectureProfile);
    add!("EnforcementProfile", qpp::EnforcementProfile);
    // Artifact 2 — Completeness Rubric / Verdict (6)
    add!("CompletenessVerdict", qcv::CompletenessVerdict);
    add!("SectionVerdict", qcv::SectionVerdict);
    add!("SpecSection", qcv::SpecSection);
    // spec_model — spec-artifact frontmatter (plan 2026-10-10 spec front end
    // phase 6, Phase 2).
    add!("EarsPattern", qspm::EarsPattern);
    add!("CriterionVerification", qspm::CriterionVerification);
    add!("SpecFrontmatter", qspm::SpecFrontmatter);
    add!("RequestFrontmatter", qspm::RequestFrontmatter);
    add!("RequirementFrontmatter", qspm::RequirementFrontmatter);
    add!(
        "InterfaceMappingFrontmatter",
        qspm::InterfaceMappingFrontmatter
    );
    add!("StoryFrontmatter", qspm::StoryFrontmatter);
    add!("SpecAcceptanceCriterion", qspm::SpecAcceptanceCriterion);
    add!("SourceCitation", qspm::SourceCitation);
    add!("SourceCitationKind", qspm::SourceCitationKind);
    add!("ExternalRef", qspm::ExternalRef);
    add!("TemplateRef", qspm::TemplateRef);
    add!("MappingRow", qspm::MappingRow);
    add!("SpecLanguage", qspm::SpecLanguage);
    add!("ProvenanceMix", qcv::ProvenanceMix);
    add!("CoverageGap", qcv::CoverageGap);
    add!("GapReason", qcv::GapReason);

    // ── qontinui-types: spec_api_events (Plan 06 broadcast taxonomy) ──
    add!("SpecApiEvent", qsae::SpecApiEvent);

    // ── qontinui-types: memory (coord-mediated memory federation —
    // plan 2026-05-22-memories-on-coord-cross-machine.md Phase 6) ──
    add!("MemoryUpsertRequest", qmem::MemoryUpsertRequest);
    add!("MemoryUpsertResponse", qmem::MemoryUpsertResponse);
    add!("MemoryRestoreRequest", qmem::MemoryRestoreRequest);
    add!("MemoryListQuery", qmem::MemoryListQuery);
    add!("MemoryRow", qmem::MemoryRow);
    add!("MemorySummary", qmem::MemorySummary);
    add!("MemoryWithHistory", qmem::MemoryWithHistory);
    add!("MemoryListResponse", qmem::MemoryListResponse);

    // ── qontinui-types: agent_commands (account-versioned agent commands —
    // plan 2026-07-29-account-versioned-agent-commands.md Phase 2). The
    // ACCOUNT-OVERRIDE layer only: the defaults ship embedded in this binary
    // (`fleet_commands.rs`), so these types model customization, never the
    // default itself. ──
    add!("AgentCommand", qac::AgentCommand);
    add!("AgentCommandVersion", qac::AgentCommandVersion);
    add!("AgentCommandError", qac::AgentCommandError);

    // ── qontinui-types: agent_text_units (the unified agent text corpus —
    // plan 2026-08-20-fleet-served-agent-skills.md Phase 1). One
    // `kind`-discriminated unit covering slash commands AND agent skills,
    // whose versions carry a `relative path → text` file map instead of a
    // single body. Registered ALONGSIDE the `AgentCommand*` block above, not
    // as an alias of it: `add!` expands to `schema_for!($ty)`, and
    // `schema_for!` on a `pub type` alias resolves to the underlying type, so
    // `add!("AgentCommand", …)` over an alias would emit a schema TITLED
    // `AgentTextUnit` under the key `AgentCommand` and redden the drift gate.
    // The `AgentCommand*` types are deleted outright once the runner's
    // `agent_commands` module reads the new corpus (Phase 4). ──
    add!("AgentTextUnit", qatu::AgentTextUnit);
    add!("AgentTextUnitVersion", qatu::AgentTextUnitVersion);
    add!("AgentTextUnitFile", qatu::AgentTextUnitFile);
    add!("AgentTextUnitError", qatu::AgentTextUnitError);
    // The EMBEDDED-DEFAULT layer (plan
    // 2026-08-31-runner-publishes-embedded-command-defaults Phase 1). The
    // corpus resolves `account override → fleet default → embedded default`,
    // and the store has never held a row for that third rung — the bodies
    // exist only inside THIS binary (`fleet_commands.rs`, the fleet skills module,
    // `fleet_agents.rs`), so qontinui-web has no baseline to diff an override
    // against. This is the type the runner publishes to close that gap.
    // Registered HERE, beside `AgentTextUnit*`, and deliberately NOT beside
    // the `AgentCommand*` block above, which the comment there records as
    // slated for deletion — a new type added to a dying family would only
    // have to be moved again.
    add!("AgentTextUnitDefault", qatu::AgentTextUnitDefault);

    // ── qontinui-types: git_ops (coord-mediated GitOp federation —
    // plan 2026-05-24-federation-verify-and-gitop.md Phase 5) ──
    add!("RecordGitOpRequest", qgo::RecordGitOpRequest);
    add!("GitOpRecord", qgo::GitOpRecord);
    add!("GitOpListResponse", qgo::GitOpListResponse);
    add!("DeviceBranchSummary", qgo::DeviceBranchSummary);

    // ── qontinui-types: apps (multi-tenant Spec API registry — Stream A) ──
    add!("App", qap::App);
    add!("RegisterAppRequest", qap::RegisterAppRequest);
    add!("UpdateAppRequest", qap::UpdateAppRequest);
    add!("AppListResponse", qap::AppListResponse);
    add!("AppError", qap::AppError);

    // ── qontinui-types: ui_bridge ──
    add!("ElementBbox", qub::ElementBbox);
    add!("ElementRect", qub::ElementRect);
    add!("ElementState", qub::ElementState);
    add!("ElementIdentifier", qub::ElementIdentifier);
    add!("UIBridgeElement", qub::UIBridgeElement);
    add!("ComponentActionInfo", qub::ComponentActionInfo);
    add!("UIBridgeComponent", qub::UIBridgeComponent);
    add!("WaitOptions", qub::WaitOptions);
    add!("ElementActionRequest", qub::ElementActionRequest);
    add!("ComponentActionRequest", qub::ComponentActionRequest);
    add!("ActionResponse", qub::ActionResponse);
    add!("DiscoveryRequest", qub::DiscoveryRequest);
    add!("DiscoveredElement", qub::DiscoveredElement);
    add!("DiscoveryResponse", qub::DiscoveryResponse);
    add!("WorkflowInfo", qub::WorkflowInfo);
    add!("UIBridgeSnapshot", qub::UIBridgeSnapshot);
    add!("UIBridgeModalInfo", qub::UIBridgeModalInfo);
    add!("UIBridgeModalStack", qub::UIBridgeModalStack);
    add!("UIBridgeCapturedToast", qub::UIBridgeCapturedToast);
    add!("UIBridgeToastContext", qub::UIBridgeToastContext);
    add!("UIBridgeUndoContext", qub::UIBridgeUndoContext);

    // ── qontinui-types: rag (extended) ──
    add!("ElementType", qr::ElementType);
    add!("BoundingBox", qr::BoundingBox);
    add!("GUIElementChunk", qr::GUIElementChunk);
    add!("EmbeddedElement", qr::EmbeddedElement);
    add!("VectorSearchResult", qr::VectorSearchResult);
    add!("ExportResult", qr::ExportResult);

    // ── qontinui-types: runner (canonical Runner entity) ──
    add!("Runner", qrn::Runner);
    add!("RunnerStatus", qrn::RunnerStatus);
    add!("RunnerUiError", qrn::RunnerUiError);
    add!("RunnerCrash", qrn::RunnerCrash);
    add!("RunnerInstance", qrn::RunnerInstance);
    add!("RunnerInstanceRole", qrn::RunnerInstanceRole);

    // ── runner-local: WS relay envelopes + backend-originated runner-status
    // events (`crate::relay_envelopes`). These bind the previously-untyped
    // payloads `mcp/backend_relay.rs::handle_outbound` ships over the WS
    // relay AND the events the Python backend pushes on the per-user
    // runner-status channel. Source of truth for the consumer-side
    // discriminated unions in `@qontinui/shared-types/tauri-events`. ──
    use crate::relay_envelopes as re;
    add!("RunnerRelayMessage", re::RunnerRelayMessage);
    add!("RunnerStatusEvent", re::RunnerStatusEvent);
    add!("RunnerConnectedConnection", re::RunnerConnectedConnection);

    // ── qontinui-types: helper_task (helper-task queue) ──
    add!("HelperTask", qht::HelperTask);
    add!("HelperAnswer", qht::HelperAnswer);
    add!("HelperTaskKind", qht::HelperTaskKind);
    add!("HelperTaskStatus", qht::HelperTaskStatus);
    add!("HelperVerdict", qht::HelperVerdict);
    add!("HelperTaskPayload", qht::HelperTaskPayload);
    add!("HelperAnswerSchema", qht::HelperAnswerSchema);
    add!("HelperTaskSource", qht::HelperTaskSource);

    // ── qontinui-types: glossary + refusal (the next-action contract) ──
    // Plan 2026-09-20-the-published-product-works-without-knowing-a-
    // development-environment-exists, C1/D1. `GlossaryTerm` is the typed id
    // union a refusal cites; the definitions table itself is data, which
    // JSON Schema cannot carry.
    add!("GlossaryTerm", qontinui_types::glossary::GlossaryTerm);
    add!("Refusal", qontinui_types::refusal::Refusal);
    add!("RefusalCode", qontinui_types::refusal::RefusalCode);
    add!("RefusalSource", qontinui_types::refusal::RefusalSource);
    add!("NextAction", qontinui_types::refusal::NextAction);
    add!("NextActionKind", qontinui_types::refusal::NextActionKind);
    // ── qontinui-types: journey (plan
    // 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time,
    // Phase 1). STRUCTS ONLY: every journey enum (`NavigationTriggerKind`,
    // `ChokePoint`, `RunKind`, `EdgeOutcome`, `FrontierReason`, `LedgerState`)
    // is `#[schemars(inline)]`, so each struct's schema carries its closed
    // value sets inline and registering the enums would add unreferenced
    // top-level names. (5) ──
    add!("JourneyNode", qj::JourneyNode);
    add!("JourneyTrigger", qj::JourneyTrigger);
    add!("JourneyEdgeObservation", qj::JourneyEdgeObservation);
    add!("FrontierEntry", qj::FrontierEntry);
    add!("JourneyLedgerHealth", qj::JourneyLedgerHealth);
    // ── journey queries + the temporal track (same plan, Phases 2 and 4).
    // The answer VALUES of `GET /apps/{app_id}/journey/*` — the shared query
    // results (their sub-types — nodes, edges, coverage, search frontier —
    // are `$defs`), the runner's two route-local answer, and the
    // vision-core timeline and edge-timing types the ledger stores and
    // `edge-timing` returns. The `Observation<T>` envelope around them is
    // registered with its own plan, not here. (11) ──
    add!("JourneyFilter", qj::JourneyFilter);
    add!("JourneyGraph", qj::JourneyGraph);
    add!("JourneyReachable", qj::JourneyReachable);
    add!("JourneySteps", qj::JourneySteps);
    add!("JourneyDeadEnds", qj::JourneyDeadEnds);
    add!("JourneyPriorKnowledge", qj::JourneyPriorKnowledge);
    add!("JourneyFrontier", qj::JourneyFrontier);
    add!(
        "JourneyUnmeasuredDepartures",
        qj::JourneyUnmeasuredDepartures
    );
    add!("JourneyArrivalDoubt", qj::JourneyArrivalDoubt);
    add!(
        "JourneyEdgeTimingAnswer",
        crate::journey_wire::JourneyEdgeTimingAnswer
    );
    add!("ChangeTimeline", qontinui_vision_core::ChangeTimeline);
    add!("EdgeTiming", qontinui_vision_core::EdgeTiming);
    // Types more than one of the answers above reference. Each is top-level so
    // the TypeScript pass imports ONE declaration instead of inlining a
    // structural copy per file (compile_typescript.mjs refuses a fork). The
    // nine envelope types are registered exactly as qontinui-runner#2118
    // (the Observation-envelope plan) registers them — `Observation<Value>`,
    // since a binding cannot be generic — and are already pending-registration
    // bindings in qontinui-schemas; whichever PR lands second drops its copy.
    // (+15) ──
    add!("JourneyCoverage", qj::JourneyCoverage);
    add!("JourneySearchFrontier", qj::JourneySearchFrontier);
    add!("JourneySearchFrontierNode", qj::JourneySearchFrontierNode);
    add!("JourneyGraphEdge", qj::JourneyGraphEdge);
    add!("DetectedAnimation", qontinui_vision_core::DetectedAnimation);
    add!(
        "MetricDistribution",
        qontinui_vision_core::MetricDistribution
    );
    {
        use qontinui_vision_core::observation as qob;
        add!("Observation", qob::Observation<serde_json::Value>);
        add!("ObservationStatus", qob::ObservationStatus);
        add!("UnknownCode", qob::UnknownCode);
        add!("UnknownInfo", qob::UnknownInfo);
        add!("Provenance", qob::Provenance);
        add!("Producer", qob::Producer);
        add!("ObservationCoverage", qob::ObservationCoverage);
        add!("UnmeasuredDimension", qob::UnmeasuredDimension);
        add!("CacheProvenance", qob::CacheProvenance);
    }
    // ── qontinui-types: outcome (plan
    // 2026-11-06-no-verification-instrument-reads-an-absence-as-a-pass D1-D3).
    // The shared three-state verdict and its fold. `UnknownCode` keeps its ONE
    // registration above (vision-core's MIT twin); the two Rust copies are
    // held to one schema by `outcome_twins_have_identical_schemas` below,
    // because each `add!` is its own `schema_for!` root and the drift check
    // compares regenerated bindings with committed ones only. `Verdict` (the
    // fold's INPUT) has a hand-written schema impl but is not registered: no
    // binding consumer reads it yet. (3) ──
    {
        use qontinui_types::outcome as qout;
        add!("AssertionOutcome", qout::AssertionOutcome);
        add!("OutcomeCounts", qout::OutcomeCounts);
        add!("FoldedOutcome", qout::FoldedOutcome);
    }
    // ── qontinui-types: page (plan
    // 2026-09-05-every-bounded-read-is-a-page-that-reads-as-a-corpus,
    // qontinui-schemas#186). The bounded-read wire contract every list
    // surface reports: `BoundedReadMeta` references `BoundKind` and
    // `FilterNarrowing` by name, so all three are top-level. (3) ──
    add!("BoundKind", qontinui_types::page::BoundKind);
    add!("BoundedReadMeta", qontinui_types::page::BoundedReadMeta);
    add!("FilterNarrowing", qontinui_types::page::FilterNarrowing);
    // ── qontinui-types: image_slot (plan
    // 2026-10-13-image-generation-and-visual-judgment Phase 14,
    // qontinui-schemas#230). The ROOT only: every `ImageSlot*` sub-type is a
    // `$defs` entry of this schema, so the generated `ImageSlotSpec.d.ts` and
    // `image_slot_spec.py` declare each one beside it. Read the
    // `qontinui_types::image_slot` module doc before registering a sub-type on
    // its own: the TypeScript generator's fork guard is why each one has a
    // single reference site. (1) ──
    add!("ImageSlotSpec", qis::ImageSlotSpec);

    // ── runner-local: execution-status channel (`orchestrator::status_events`)
    // — session 4e (plan 2026-09-12-residual-work-from-the-april-2026-plan-audit
    // Phase 3). The snake_case wire events the frontend's `useExecutionStatus`
    // folds into its display state; published under the `Raw*` names the
    // hand-authored mirror in `ts/src/execution/_api.ts` Tier 3 always used. ──
    add!("TaskComplexity", tep::TaskComplexity);
    add!("HookTrigger", tep::HookTrigger);
    add!("RawRoutingDecisionPayload", tep::RoutingDecisionPayload);
    add!("RawRetryAttemptPayload", tep::RetryAttemptPayload);
    add!("RawRetryStatePayload", tep::RetryStatePayload);
    add!("RawTokenCountPayload", tep::TokenCountPayload);
    add!("RawCompressionResultPayload", tep::CompressionResultPayload);
    add!("RawHookExecutionPayload", tep::HookExecutionPayload);
    add!("RawExecutionStatusEvent", tep::ExecutionStatusEvent);

    // ── runner-local: known issues (`crate::known_issue_types`, the wire of the
    // `known_issues` Tauri commands) — session 4e. Generic names carry a
    // `KnownIssue*` title so they cannot collide in this flat registry. ──
    use crate::known_issue_types as kit;
    add!("KnownIssueCategory", kit::IssueCategory);
    add!("KnownIssueScopeType", kit::ScopeType);
    add!("KnownIssueDetectionMethod", kit::DetectionMethod);
    add!("KnownIssueSeverity", kit::IssueSeverity);
    add!("KnownIssueStatus", kit::IssueStatus);
    add!("KnownIssueProvenance", kit::IssueProvenance);
    add!("KnownIssue", kit::KnownIssue);
    add!("CreateKnownIssueRequest", kit::CreateKnownIssueRequest);
    add!("UpdateKnownIssueRequest", kit::UpdateKnownIssueRequest);
    add!("ListKnownIssuesQuery", kit::ListKnownIssuesQuery);
    add!("IssuePatternTemplate", kit::IssuePatternTemplate);
    add!(
        "CreatePatternTemplateRequest",
        kit::CreatePatternTemplateRequest
    );
    add!("IssuePatternTemplateParameter", kit::TemplateParameter);

    // ── runner-local: skills (`crate::skill_types`, the skill registry's wire)
    // — session 4e. The first six are schema-only vocabularies for fields that
    // stay free `String`s in serde; see that module's doc. ──
    use crate::skill_types as sk;
    add!("SkillCategory", sk::SkillCategory);
    add!("SkillParameterType", sk::SkillParameterType);
    add!("SkillAllowedPhase", sk::SkillAllowedPhase);
    add!("SkillApprovalStatus", sk::SkillApprovalStatus);
    add!("SkillExportContentType", sk::SkillExportContentType);
    add!("SkillSource", sk::SkillSourceSchema);
    add!("SkillParameterOption", sk::SkillParameterOption);
    add!("SkillAuthor", sk::SkillAuthor);
    add!("SkillParameter", sk::SkillParameter);
    add!("SkillParameterDependency", sk::ParameterDependency);
    add!("SkillRef", sk::SkillRef);
    add!("SkillTemplate", sk::SkillTemplate);
    add!("SkillDefinition", sk::SkillDefinition);
    add!("SkillOrigin", sk::SkillOrigin);
    add!("SkillExportManifest", sk::SkillExportManifest);
    add!("SkillExport", sk::SkillExport);
    add!("SkillImportResult", sk::SkillImportResult);

    // ── runner-local: UI Bridge structured action plan — the RESPONSE side of
    // `/ui-bridge/.../action-plan` (`crate::ui_bridge_action_plan`) — session
    // 4e. `ActionPlanResponse` publishes as `ActionPlanResult`, the TS name. ──
    use crate::ui_bridge_action_plan as uap;
    add!("PlannedActionResult", uap::PlannedActionResult);
    add!("ActionPlanResult", uap::ActionPlanResponse);

    // Sorted recursively: schemars stores a schema as a `serde_json::Value`,
    // and with `preserve_order` on (pulled in by `agent-client-protocol`)
    // properties and `$defs` would follow declaration order, rewriting every
    // generated TS/Python file in qontinui-schemas. Sorting restores the
    // alphabetical order the checked-in generated types were built from.
    crate::util::json_canon::sort_keys(Value::Object(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_export_all_schemas() {
        let schemas = export_all_schemas();
        let obj = schemas.as_object().unwrap();

        // Verify all expected types are present
        assert!(
            obj.contains_key("WorkerOutput"),
            "Missing WorkerOutput schema"
        );
        assert!(
            obj.contains_key("AgenticPhaseOutput"),
            "Missing AgenticPhaseOutput schema"
        );
        assert!(obj.contains_key("AppEvent"), "Missing AppEvent schema");
        assert!(obj.contains_key("FlowEvent"), "Missing FlowEvent schema");
        assert!(
            obj.contains_key("UiBridgeRequestEnvelope"),
            "Missing UiBridgeRequestEnvelope schema"
        );
        assert!(
            obj.contains_key("UiBridgeResponseEnvelope"),
            "Missing UiBridgeResponseEnvelope schema"
        );
        assert!(
            obj.contains_key("SpecApiEvent"),
            "Missing SpecApiEvent schema (Plan 06)"
        );
        assert!(obj.contains_key("HelperTask"), "Missing HelperTask schema");
        assert!(
            obj.contains_key("HelperAnswer"),
            "Missing HelperAnswer schema"
        );
        // 531 + the 10 Projects-dashboard types (SavedProject, ProjectSnapshot,
        // ProcessStatusLite, SessionSource, SessionLite, GitCommitLite, GitLite,
        // PendingQuestion, HealthLevel, HealthLite) + the 2 agent-command types
        // (AgentCommand, AgentCommandVersion — plan
        // 2026-07-29-account-versioned-agent-commands) + the 1 agent-command
        // write-boundary error type (AgentCommandError — qontinui-schemas
        // commit b6c471ea, "define the agent-command write boundary")
        // + the 4 agent-text-unit types (AgentTextUnit, AgentTextUnitVersion,
        // AgentTextUnitFile, AgentTextUnitError — plan
        // 2026-08-20-fleet-served-agent-skills Phase 1) = 548
        // + the 1 embedded-default type (AgentTextUnitDefault — plan
        // 2026-08-31-runner-publishes-embedded-command-defaults Phase 1) = 549
        // - the 1 recommendation-review payload (RecommendationReviewDecisionPayload,
        // deleted with the plan/task board by Phase 4 of
        // 2026-09-12-consolidate-local-orchestration-onto-conductor) = 548
        // + the 2 per-instance runner types (RunnerInstance, RunnerInstanceRole —
        // plan 2026-09-20-runner-selector-drives-a-transport-not-a-target
        // Phase 6) = 550
        // + the 3 step structs the typed dispatch gained (SpecCheckStep,
        // WrapperActionStep, EffectCheckStep — plan
        // 2026-09-24-typed-step-dispatch-covers-every-registered-handler
        // Phase 2) = 553
        // + the 1 component_action target (UiBridgeComponentActionTarget —
        // plan 2026-09-25-builder-ui-bridge-steps-lose-action-and-url
        // Phase 3) = 554
        // + the 6 glossary/refusal types (GlossaryTerm, Refusal, RefusalCode,
        // RefusalSource, NextAction, NextActionKind — plan
        // 2026-09-20-the-published-product-works-without-knowing-a-development-environment-exists
        // C1/D1) = 560
        // + the 1 scheduler probe condition (ProbeCondition — plan
        // 2026-09-29-quiet-is-measured-by-session-existence-and-machine-wide-so-a-24x7-box-never-gets-one
        // Phase 4) = 561.
        // + the 5 journey structs (JourneyNode, JourneyTrigger,
        // JourneyEdgeObservation, FrontierEntry, JourneyLedgerHealth — plan
        // 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time
        // Phase 1; the journey enums are schemars-inline) = 566.
        // + the 3 bounded-read page types (BoundKind, BoundedReadMeta,
        // FilterNarrowing — plan
        // 2026-09-05-every-bounded-read-is-a-page-that-reads-as-a-corpus,
        // qontinui-schemas#186) = 569.
        // + the 1 image-slot spec (ImageSlotSpec — plan
        // 2026-10-13-image-generation-and-visual-judgment Phase 14,
        // qontinui-schemas#230; its sub-types are `$defs`) = 570.
        // + the 11 journey query / temporal-track answer types (JourneyFilter,
        // JourneyGraph, JourneyReachable, JourneySteps, JourneyDeadEnds,
        // JourneyPriorKnowledge, JourneyFrontier, JourneyUnmeasuredDepartures,
        // JourneyEdgeTimingAnswer, ChangeTimeline, EdgeTiming — plan
        // 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time
        // Phases 2 and 4) = 581.
        // + the 15 types those answers share (JourneyCoverage,
        // JourneySearchFrontier, JourneySearchFrontierNode, JourneyGraphEdge,
        // DetectedAnimation, MetricDistribution, and the 9 Observation-envelope
        // types) so the TS pass declares each once = 596.
        // + JourneyArrivalDoubt (shared by JourneyGraph and
        // JourneyPriorKnowledge) = 597.
        // + the 14 spec_model spec-artifact frontmatter types (EarsPattern,
        // CriterionVerification, SpecFrontmatter, RequestFrontmatter,
        // RequirementFrontmatter, InterfaceMappingFrontmatter, StoryFrontmatter,
        // SpecAcceptanceCriterion, SourceCitation, SourceCitationKind,
        // ExternalRef, TemplateRef, MappingRow, SpecLanguage) = 611.
        // + the 13 recurring-agent types (ManagedBy, RecurringAgentDispatchRole,
        // RecurringAgentOs, RecurringAgentTarget, RecurringAgentExcludedValue,
        // RecurringAgentParamKind,
        // RecurringAgentParamDef, RecurringAgentParamSchema, RecurringAgentSpec,
        // RecurringAgentState, RecurringAgentOverride, RecurringAgentStatus,
        // RecurringAgentStatusReport — plan
        // 2026-10-29-recurring-agents-declared-in-coord-reconciled-by-runner
        // Phase 4a) = 624.
        // - the 4 orchestrator verifier result types (DomainVerificationResult,
        // VerificationResult, IterationVerificationResults,
        // TaskCompletionResult — deleted with the unreachable orchestrator
        // verifier that alone filled them, plan
        // 2026-11-06-a-product-workflow-verification-with-nothing-to-check-never-reports-passed
        // Phase 6) = 620.
        // - VerificationAgentContext (its only producer, the orchestrator
        // verifier's context builder, went with the types above; coord
        // finding 7c536351) = 619.
        // + the 4 terminal-layout types (TerminalLayout, TerminalLayoutRunner,
        // TerminalLayoutPage, TerminalLayoutSession — the GET /terminal-layout
        // body, plan
        // 2026-11-08-save-per-tab-runner-session-lists-on-sessions-page-kept-14-days
        // Phase 1) = 623.
        // - WorkerCoordinationMessage and ExtendIterationsRequest (no producer
        // and no consumer; deleted from qontinui-types, plan
        // 2026-11-09-reflection-reports-only-what-it-judged-and-the-dead-verifier-leaves-no-residue
        // Phase 9) = 621.
        // + CommandOutput (the scheduler Command task's output policy,
        // qontinui-schemas#356) = 622.
        // - the 3 Historical Playback execution types (HistoricalActionQuery,
        // HistoricalActionResult, PlaybackFrameRequest — no product reader
        // or writer; plan
        // 2026-12-04-historical-playback-schema-deletion-successor Phase 1,
        // first attempted in qontinui-runner#2802, unmerged) = 619.
        // + the 3 shared-verdict types (AssertionOutcome, OutcomeCounts,
        // FoldedOutcome — plan
        // 2026-11-06-no-verification-instrument-reads-an-absence-as-a-pass
        // Phase 1c; spec-check's `AssertionOutcome` is renamed
        // `SpecAssertionVerdict`, so it adds none) = 622.
        // + the 3 cli_session types (CapabilityState, CliProfile,
        // SessionFailure — plan
        // 2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy
        // Phase 4) = 625.
        // + the 41 session-4e runner-local types (9 execution-status, 13 known
        // issues, 17 skills, 2 action-plan responses; plan
        // 2026-09-12-residual-work-from-the-april-2026-plan-audit Phase 3) = 666.
        // The codegen's "Processing N top-level types" line should read 666 here.
        assert_eq!(obj.len(), 666, "Expected 666 schema entries");
        // Nothing in the product fills these any more, so registering one
        // again would export a DTO that has no producer.
        for removed in [
            "DomainVerificationResult",
            "VerificationResult",
            "IterationVerificationResults",
            "TaskCompletionResult",
            "VerificationAgentContext",
            "WorkerCoordinationMessage",
            "ExtendIterationsRequest",
            "HistoricalActionQuery",
            "HistoricalActionResult",
            "PlaybackFrameRequest",
        ] {
            assert!(
                !obj.contains_key(removed),
                "{removed} has no producer and must not be exported"
            );
        }
        for layout in [
            "TerminalLayout",
            "TerminalLayoutRunner",
            "TerminalLayoutPage",
            "TerminalLayoutSession",
        ] {
            assert!(obj.contains_key(layout), "Missing {layout} schema");
        }
        for verdict in [
            "SpecAssertionVerdict",
            "AssertionOutcome",
            "OutcomeCounts",
            "FoldedOutcome",
            "UnknownCode",
        ] {
            assert!(obj.contains_key(verdict), "Missing {verdict} schema");
        }
        for recurring in [
            "ManagedBy",
            "RecurringAgentTarget",
            "RecurringAgentExcludedValue",
            "RecurringAgentParamSchema",
            "RecurringAgentSpec",
            "RecurringAgentStatus",
            "RecurringAgentStatusReport",
        ] {
            assert!(obj.contains_key(recurring), "Missing {recurring} schema");
        }
        for journey in [
            "JourneyNode",
            "JourneyTrigger",
            "JourneyEdgeObservation",
            "FrontierEntry",
            "JourneyLedgerHealth",
            "JourneyFilter",
            "JourneyGraph",
            "JourneyReachable",
            "JourneySteps",
            "JourneyDeadEnds",
            "JourneyPriorKnowledge",
            "JourneyFrontier",
            "JourneyUnmeasuredDepartures",
            "JourneyArrivalDoubt",
            "JourneyEdgeTimingAnswer",
            "ChangeTimeline",
            "EdgeTiming",
        ] {
            assert!(obj.contains_key(journey), "Missing {journey} schema");
        }
        for page in ["BoundKind", "BoundedReadMeta", "FilterNarrowing"] {
            assert!(obj.contains_key(page), "Missing {page} schema");
        }
        assert!(
            obj.contains_key("ImageSlotSpec"),
            "Missing ImageSlotSpec schema from qontinui_types::image_slot"
        );
        for name in [
            "RawExecutionStatusEvent",
            "KnownIssue",
            "SkillDefinition",
            "ActionPlanResult",
        ] {
            assert!(obj.contains_key(name), "Missing {name} schema (session 4e)");
        }
        assert!(
            obj.contains_key("RunnerInstance") && obj.contains_key("RunnerInstanceRole"),
            "Missing RunnerInstance / RunnerInstanceRole schema"
        );

        // Sanity-check that qontinui_types re-exports are present
        assert!(
            obj.contains_key("Constraint"),
            "Missing Constraint schema from qontinui_types::constraints"
        );
        assert!(
            obj.contains_key("ScheduledTask"),
            "Missing ScheduledTask schema from qontinui_types::scheduler"
        );
        assert!(
            obj.contains_key("UnifiedWorkflow"),
            "Missing UnifiedWorkflow schema from qontinui_types::workflow"
        );
    }

    #[test]
    fn session_4e_schema_shapes_are_pinned() {
        // The generated bindings depend on these three schemars behaviours;
        // pin them here so a schemars upgrade cannot change them unnoticed.
        let schemas = export_all_schemas();

        // OpenVocab<V> is `anyOf [V, string]`.
        let category = &schemas["SkillDefinition"]["properties"]["category"];
        let any_of = category["anyOf"].as_array().expect("category is anyOf");
        assert_eq!(any_of.len(), 2, "{category}");
        assert_eq!(any_of[1], serde_json::json!({ "type": "string" }));

        // Nullable<T> is required AND nullable.
        let routing = &schemas["RawRoutingDecisionPayload"];
        let required = routing["required"].as_array().unwrap();
        assert!(required.contains(&serde_json::json!("prompt_preview")));
        assert!(routing["properties"]["prompt_preview"]["type"]
            .as_array()
            .is_some_and(|t| t.contains(&serde_json::json!("null"))));

        // Every execution-status variant is a closed object that still names
        // its `type` tag, so `additionalProperties: false` cannot reject it.
        let variants = schemas["RawExecutionStatusEvent"]["oneOf"]
            .as_array()
            .expect("tagged union is oneOf");
        assert_eq!(variants.len(), 7);
        for v in variants {
            assert_eq!(v["additionalProperties"], serde_json::json!(false), "{v}");
            assert!(v["properties"]["type"].is_object(), "{v}");
            assert!(v["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("type")));
        }
    }

    /// The TypeScript codegen resolves a `$ref` by the target's `title`
    /// first, so a type registered under a name its title does not carry can
    /// bind to an unrelated type: `kit::IssueSeverity` without its
    /// `KnownIssueSeverity` title would resolve to the findings
    /// `IssueSeverity` registered above.
    #[test]
    fn session_4e_titles_match_their_registered_names() {
        let schemas = export_all_schemas();
        for name in [
            "TaskComplexity",
            "HookTrigger",
            "RawRoutingDecisionPayload",
            "RawRetryAttemptPayload",
            "RawRetryStatePayload",
            "RawTokenCountPayload",
            "RawCompressionResultPayload",
            "RawHookExecutionPayload",
            "RawExecutionStatusEvent",
            "KnownIssueCategory",
            "KnownIssueScopeType",
            "KnownIssueDetectionMethod",
            "KnownIssueSeverity",
            "KnownIssueStatus",
            "KnownIssueProvenance",
            "KnownIssue",
            "CreateKnownIssueRequest",
            "UpdateKnownIssueRequest",
            "ListKnownIssuesQuery",
            "IssuePatternTemplate",
            "CreatePatternTemplateRequest",
            "IssuePatternTemplateParameter",
            "SkillCategory",
            "SkillParameterType",
            "SkillAllowedPhase",
            "SkillApprovalStatus",
            "SkillExportContentType",
            "SkillSource",
            "SkillParameterOption",
            "SkillAuthor",
            "SkillParameter",
            "SkillParameterDependency",
            "SkillRef",
            "SkillTemplate",
            "SkillDefinition",
            "SkillOrigin",
            "SkillExportManifest",
            "SkillExport",
            "SkillImportResult",
            "PlannedActionResult",
            "ActionPlanResult",
        ] {
            assert_eq!(schemas[name]["title"], serde_json::json!(name), "{name}");
        }
    }

    #[test]
    fn test_worker_output_schema_has_properties() {
        let schemas = export_all_schemas();
        let worker = &schemas["WorkerOutput"];
        assert!(
            worker.get("properties").is_some() || worker.get("$defs").is_some(),
            "WorkerOutput schema should have properties or $defs"
        );
    }

    #[test]
    fn test_app_event_schema_has_variants() {
        let schemas = export_all_schemas();
        let app_event = &schemas["AppEvent"];
        // Tagged enum should produce oneOf or similar structure
        let schema_str = serde_json::to_string(app_event).unwrap();
        assert!(
            schema_str.contains("ExecutorEvent") || schema_str.contains("event_type"),
            "AppEvent schema should reference its variants"
        );
    }

    /// Every object in the export iterates in sorted key order, whatever
    /// serde_json's `preserve_order` says. The checked-in generated TS/Python
    /// types in qontinui-schemas are built from this output, so a key order
    /// that followed field declaration order would rewrite nearly every file.
    #[test]
    fn test_export_keys_are_sorted_recursively() {
        fn assert_sorted(v: &Value, path: &str) {
            match v {
                Value::Object(m) => {
                    let keys: Vec<&String> = m.keys().collect();
                    let mut sorted = keys.clone();
                    sorted.sort();
                    assert_eq!(keys, sorted, "unsorted keys at {path}");
                    for (k, child) in m {
                        assert_sorted(child, &format!("{path}/{k}"));
                    }
                }
                Value::Array(a) => {
                    for (i, child) in a.iter().enumerate() {
                        assert_sorted(child, &format!("{path}[{i}]"));
                    }
                }
                _ => {}
            }
        }
        assert_sorted(&export_all_schemas(), "");
    }

    /// The presence loop in `test_export_all_schemas` only proves each
    /// verdict key exists, so registering the wrong type under one of those
    /// names would keep it green. Each entry must BE its type's schema, in
    /// the form `add!` exports. Mutation: registering another type under a
    /// verdict name — `qsc::SpecAssertionVerdict` as `AssertionOutcome`,
    /// `OutcomeCounts` and `FoldedOutcome` swapped, or `qout::AssertionOutcome`
    /// as `SpecAssertionVerdict` — reds this. Registering vision-core's
    /// `AssertionOutcome` as `AssertionOutcome` would NOT, and need not:
    /// `outcome_twins_have_identical_schemas` holds that twin to the same
    /// schema, so the exported entry would be byte-identical. The same holds
    /// for `UnknownCode`: registering qontinui-types' AGPL copy in place of
    /// vision-core's MIT one would not red this either (the twins are held
    /// schema-identical), and the bindings cannot show which crate's copy is
    /// registered; a non-twin type under that name does red it.
    #[test]
    fn verdict_entries_are_their_own_types_schemas() {
        use qontinui_types::outcome as qout;
        use qontinui_types::spec_check::SpecAssertionVerdict;
        let schemas = export_all_schemas();
        assert_eq!(
            schemas["AssertionOutcome"],
            serde_json::to_value(schema_for!(qout::AssertionOutcome)).unwrap(),
            "AssertionOutcome is registered as another type"
        );
        assert_eq!(
            schemas["OutcomeCounts"],
            serde_json::to_value(schema_for!(qout::OutcomeCounts)).unwrap(),
            "OutcomeCounts is registered as another type"
        );
        assert_eq!(
            schemas["FoldedOutcome"],
            serde_json::to_value(schema_for!(qout::FoldedOutcome)).unwrap(),
            "FoldedOutcome is registered as another type"
        );
        assert_eq!(
            schemas["SpecAssertionVerdict"],
            serde_json::to_value(schema_for!(SpecAssertionVerdict)).unwrap(),
            "SpecAssertionVerdict is registered as another type"
        );
        assert_eq!(
            schemas["UnknownCode"],
            serde_json::to_value(schema_for!(qontinui_vision_core::observation::UnknownCode))
                .unwrap(),
            "UnknownCode is registered as another type"
        );
    }

    /// The two Rust copies of the shared vocabulary — qontinui-types' AGPL
    /// `outcome` module and vision-core's MIT twin (plan
    /// 2026-11-06-no-verification-instrument-reads-an-absence-as-a-pass D2) —
    /// must serialize to ONE schema. Only `UnknownCode` from vision-core is
    /// registered, and qontinui-types' `FoldedOutcome` / `SpecAssertionVerdict`
    /// reference it by name, so a member present in one copy and not the
    /// other would generate bindings that silently disagree with half the
    /// Rust. This is the one crate that links both copies, so the pin lives
    /// here.
    #[test]
    fn outcome_twins_have_identical_schemas() {
        let types_code =
            serde_json::to_value(schema_for!(qontinui_types::outcome::UnknownCode)).unwrap();
        let vision_code =
            serde_json::to_value(schema_for!(qontinui_vision_core::UnknownCode)).unwrap();
        assert_eq!(
            types_code, vision_code,
            "UnknownCode: qontinui-types and vision-core schemas diverged"
        );

        let types_outcome =
            serde_json::to_value(schema_for!(qontinui_types::outcome::AssertionOutcome)).unwrap();
        let vision_outcome =
            serde_json::to_value(schema_for!(qontinui_vision_core::AssertionOutcome)).unwrap();
        assert_eq!(
            types_outcome, vision_outcome,
            "AssertionOutcome: qontinui-types and vision-core schemas diverged"
        );
    }

    /// The pin above compares two schemas, so it is only as strong as what a
    /// schema carries: prove a dropped member WOULD change it, without
    /// editing either crate.
    #[test]
    fn unknown_code_schema_names_every_member() {
        let schema =
            serde_json::to_value(schema_for!(qontinui_types::outcome::UnknownCode)).unwrap();
        let text = schema.to_string();
        for code in qontinui_types::outcome::UnknownCode::ALL {
            assert!(
                text.contains(&format!("\"{}\"", code.as_str())),
                "UnknownCode schema omits {}",
                code.as_str()
            );
        }
    }
}
