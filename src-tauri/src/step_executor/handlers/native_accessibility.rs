//! Native Accessibility step handler.
//!
//! Drives desktop automation through the Rust `AccessibilityManager` directly,
//! bypassing any Python HAL layer. Supports capturing the accessibility tree,
//! clicking, typing, focusing, querying, and generating AI-friendly context.
//!
//! The steps of one workflow run share one connection, which no other run and
//! not the Accessibility Explorer can point elsewhere. A `capture` that names
//! another target than the connected one moves it there. The other actions work
//! on the last capture, so they fail instead when they name another target.

use async_trait::async_trait;
use serde_json::json;
use tracing::{debug, info};

use super::{HandlerContext, StepHandler, StepHandlerResult};
use crate::step_executor::ExecutionStepConfig;
use qontinui_runner_lib::accessibility::connections::OwnerHold;
use qontinui_runner_lib::accessibility::model::UnifiedRole;
use qontinui_runner_lib::accessibility::query::QueryBuilder;
use qontinui_runner_lib::accessibility::traits::ConnectionTarget;
use qontinui_runner_lib::accessibility::AccessibilityManager;

/// Default timeout for connecting to an accessibility source (ms).
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5000;

/// Default max elements for ai_context output.
const DEFAULT_MAX_ELEMENTS: usize = 50;

/// Step handler for native desktop accessibility operations.
///
/// Reads action-specific parameters from the `ExecutionStepConfig` fields
/// prefixed with `a11y_`, and the run's connection in `HandlerContext::a11y`.
pub struct NativeAccessibilityHandler;

/// Shown when the connection ended while a step waited for it.
const RUN_ENDED: &str = "The workflow run's accessibility connection has ended";

/// The target a step names, or `None` if it leaves that open.
fn named_target(step: &ExecutionStepConfig) -> Result<Option<ConnectionTarget>, String> {
    non_blank(step.a11y_target.as_deref())
        .map(ConnectionTarget::parse)
        .transpose()
        .map_err(|e| format!("Unreadable 'a11y_target': {}", e))
}

/// Check that a step which works on the last capture can do so: the connection
/// is open, and is on the target the step names, if it names one.
fn check_connected(step: &ExecutionStepConfig, mgr: &AccessibilityManager) -> Result<(), String> {
    let Some(connected) = mgr.connected_target() else {
        return Err("Not connected to accessibility source".to_string());
    };
    match named_target(step)? {
        Some(named) if !named.is_same_as(connected) => Err(format!(
            "This step names {}, but the run is connected to {}. \
             Run a 'capture' step for that target first.",
            named, connected
        )),
        _ => Ok(()),
    }
}

#[async_trait]
impl StepHandler for NativeAccessibilityHandler {
    fn step_type(&self) -> &'static str {
        "native_accessibility"
    }

    fn display_name(&self) -> &'static str {
        "Native Accessibility"
    }

    async fn execute(
        &self,
        step: &ExecutionStepConfig,
        context: &HandlerContext,
    ) -> StepHandlerResult {
        // Check the feature flag — if use_rust_accessibility is disabled, reject the step
        let settings = crate::settings::get_accessibility_settings();
        if !settings.use_rust_accessibility {
            return StepHandlerResult::failure(
                "Native accessibility is disabled. \
                 Enable 'use_rust_accessibility' in Accessibility Settings to use this step type.",
            );
        }

        let Some(connection) = context.a11y.as_ref() else {
            return StepHandlerResult::failure(
                "No accessibility connection available — \
                 native accessibility requires a Tauri runtime",
            );
        };

        let action = match step.a11y_action.as_deref() {
            Some(a) => a,
            None => {
                return StepHandlerResult::failure(
                    "Missing 'a11y_action' field. \
                     Valid actions: capture, click, type, focus, query, ai_context",
                )
            }
        };

        info!(
            "Native accessibility action: '{}' (step: {})",
            action,
            step.name.as_deref().unwrap_or("unnamed")
        );

        match action {
            "capture" => self.action_capture(step, connection).await,
            "click" => self.action_click(step, connection).await,
            "type" => self.action_type(step, connection).await,
            "focus" => self.action_focus(step, connection).await,
            "query" => self.action_query(step, connection).await,
            "ai_context" => self.action_ai_context(step, connection).await,
            unknown => StepHandlerResult::failure(format!(
                "Unknown a11y action: '{}'. \
                 Valid actions: capture, click, type, focus, query, ai_context",
                unknown
            )),
        }
    }
}

impl NativeAccessibilityHandler {
    // ------------------------------------------------------------------
    // Action implementations
    // ------------------------------------------------------------------

    async fn action_capture(
        &self,
        step: &ExecutionStepConfig,
        connection: &OwnerHold,
    ) -> StepHandlerResult {
        let named = match named_target(step) {
            Ok(named) => named,
            Err(e) => return StepHandlerResult::failure(e),
        };

        let lease = connection.lease();
        let Ok(mut mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };

        // A step that names no target stays where the run is connected.
        let target = named
            .or_else(|| mgr.connected_target().cloned())
            .unwrap_or(ConnectionTarget::Desktop);
        if let Err(e) = mgr
            .ensure_connected(target, DEFAULT_CONNECT_TIMEOUT_MS)
            .await
        {
            return StepHandlerResult::failure(format!(
                "Failed to connect to accessibility source: {}",
                e
            ));
        }

        let max_depth = step.a11y_max_depth;
        let include_hidden = step.a11y_include_hidden.unwrap_or(false);

        match mgr.capture(max_depth, include_hidden).await {
            Ok(snapshot) => {
                let summary = json!({
                    "total_nodes": snapshot.total_nodes,
                    "interactive_nodes": snapshot.interactive_nodes,
                    "title": snapshot.title,
                    "url": snapshot.url,
                    "source": format!("{:?}", snapshot.source),
                });
                info!(
                    "Captured accessibility tree: {} nodes ({} interactive)",
                    snapshot.total_nodes, snapshot.interactive_nodes
                );
                StepHandlerResult::success_with_data(summary)
            }
            Err(e) => StepHandlerResult::failure(format!("Capture failed: {}", e)),
        }
    }

    async fn action_click(
        &self,
        step: &ExecutionStepConfig,
        connection: &OwnerHold,
    ) -> StepHandlerResult {
        let ref_id = match step.a11y_ref_id.as_deref() {
            Some(r) => r,
            None => {
                return StepHandlerResult::failure(
                    "Missing 'a11y_ref_id' — click requires a ref ID (e.g. \"@e3\")",
                )
            }
        };

        let lease = connection.lease();
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_connected(step, &mgr) {
            return StepHandlerResult::failure(e);
        }

        match mgr.click(ref_id).await {
            Ok(result) => {
                debug!("Click result: {:?}", result);
                if result.success {
                    StepHandlerResult::success_with_data(
                        serde_json::to_value(&result).unwrap_or(json!({"success": true})),
                    )
                } else {
                    StepHandlerResult::failure(
                        result
                            .error
                            .unwrap_or_else(|| "Click failed (unknown error)".to_string()),
                    )
                }
            }
            Err(e) => StepHandlerResult::failure(format!("Click failed: {}", e)),
        }
    }

    async fn action_type(
        &self,
        step: &ExecutionStepConfig,
        connection: &OwnerHold,
    ) -> StepHandlerResult {
        let ref_id = match step.a11y_ref_id.as_deref() {
            Some(r) => r,
            None => {
                return StepHandlerResult::failure(
                    "Missing 'a11y_ref_id' — type requires a ref ID (e.g. \"@e5\")",
                )
            }
        };
        let text = match step.a11y_text.as_deref() {
            Some(t) => t,
            None => {
                return StepHandlerResult::failure(
                    "Missing 'a11y_text' — type action requires text to enter",
                )
            }
        };

        let clear_first = step.a11y_clear_first.unwrap_or(false);

        let lease = connection.lease();
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_connected(step, &mgr) {
            return StepHandlerResult::failure(e);
        }

        match mgr.type_text(ref_id, text, clear_first).await {
            Ok(result) => {
                debug!("Type result: {:?}", result);
                if result.success {
                    StepHandlerResult::success_with_data(
                        serde_json::to_value(&result).unwrap_or(json!({"success": true})),
                    )
                } else {
                    StepHandlerResult::failure(
                        result
                            .error
                            .unwrap_or_else(|| "Type failed (unknown error)".to_string()),
                    )
                }
            }
            Err(e) => StepHandlerResult::failure(format!("Type failed: {}", e)),
        }
    }

    async fn action_focus(
        &self,
        step: &ExecutionStepConfig,
        connection: &OwnerHold,
    ) -> StepHandlerResult {
        let ref_id = match step.a11y_ref_id.as_deref() {
            Some(r) => r,
            None => {
                return StepHandlerResult::failure(
                    "Missing 'a11y_ref_id' — focus requires a ref ID (e.g. \"@e2\")",
                )
            }
        };

        let lease = connection.lease();
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_connected(step, &mgr) {
            return StepHandlerResult::failure(e);
        }

        match mgr.focus(ref_id).await {
            Ok(result) => {
                debug!("Focus result: {:?}", result);
                if result.success {
                    StepHandlerResult::success_with_data(
                        serde_json::to_value(&result).unwrap_or(json!({"success": true})),
                    )
                } else {
                    StepHandlerResult::failure(
                        result
                            .error
                            .unwrap_or_else(|| "Focus failed (unknown error)".to_string()),
                    )
                }
            }
            Err(e) => StepHandlerResult::failure(format!("Focus failed: {}", e)),
        }
    }

    /// Apply the step's `a11y_query_*` filters to `builder`.
    ///
    /// Pure (no manager / context access) so the filter mapping is unit-testable.
    /// Returns the user-facing failure message for an unknown role name.
    /// Label, automation ID and class name filters are skipped when blank
    /// (empty or whitespace-only), so an empty field left behind by a step
    /// editor does not filter every node out. A non-blank value is matched
    /// exactly as given — never trimmed — so a selector generated from a node
    /// whose native value carries whitespace still matches that node.
    fn build_query(
        step: &ExecutionStepConfig,
        mut builder: QueryBuilder,
    ) -> Result<QueryBuilder, String> {
        if let Some(ref role_str) = step.a11y_query_role {
            // Deserialize the role string via serde (uses rename_all = "snake_case").
            match serde_json::from_value::<UnifiedRole>(serde_json::Value::String(role_str.clone()))
            {
                Ok(role) => {
                    builder = builder.by_role(role);
                }
                Err(_) => {
                    return Err(format!(
                        "Unknown accessibility role: '{}'. \
                         Use snake_case role names (e.g. 'button', 'textbox').",
                        role_str
                    ));
                }
            }
        }

        if let Some(label) = non_blank(step.a11y_query_label.as_deref()) {
            builder = builder.by_label(label);
        }

        if let Some(id) = non_blank(step.a11y_query_automation_id.as_deref()) {
            builder = builder.by_automation_id(id);
        }

        if let Some(class_name) = non_blank(step.a11y_query_class_name.as_deref()) {
            builder = builder.by_class_name(class_name);
        }

        if step.a11y_interactive_only.unwrap_or(false) {
            builder = builder.interactive();
        }

        Ok(builder)
    }

    async fn action_query(
        &self,
        step: &ExecutionStepConfig,
        connection: &OwnerHold,
    ) -> StepHandlerResult {
        let lease = connection.lease();
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_connected(step, &mgr) {
            return StepHandlerResult::failure(e);
        }

        let snapshot = match mgr.snapshot().await {
            Some(s) => s,
            None => {
                return StepHandlerResult::failure(
                    "No cached accessibility snapshot — run a 'capture' action first",
                )
            }
        };

        // Build query from step fields.
        let builder = match Self::build_query(step, mgr.query()) {
            Ok(b) => b,
            Err(e) => return StepHandlerResult::failure(e),
        };

        let results = builder.find_all(&snapshot.root);

        let nodes_json: Vec<serde_json::Value> = results
            .iter()
            .map(|node| {
                json!({
                    "ref": node.ref_id,
                    "role": node.role.as_str(),
                    "name": node.name,
                    "value": node.value,
                    "is_interactive": node.is_interactive,
                    "focused": node.state.is_focused,
                    "disabled": node.state.is_disabled,
                })
            })
            .collect();

        info!("Query returned {} matching nodes", nodes_json.len());
        StepHandlerResult::success_with_data(json!({
            "count": nodes_json.len(),
            "nodes": nodes_json,
        }))
    }

    async fn action_ai_context(
        &self,
        step: &ExecutionStepConfig,
        connection: &OwnerHold,
    ) -> StepHandlerResult {
        let lease = connection.lease();
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_connected(step, &mgr) {
            return StepHandlerResult::failure(e);
        }

        let max_elements = step
            .a11y_max_elements
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_MAX_ELEMENTS);
        let interactive_only = step.a11y_interactive_only.unwrap_or(false);

        let text = mgr.to_ai_context(max_elements, interactive_only).await;

        info!(
            "Generated AI context: {} chars, max_elements={}, interactive_only={}",
            text.len(),
            max_elements,
            interactive_only
        );
        StepHandlerResult::success_with_data(json!({
            "ai_context": text,
            "length": text.len(),
        }))
    }
}

/// An optional string field as given, or `None` when absent or blank
/// (empty or whitespace-only). Deliberately not trimmed: see `build_query`.
fn non_blank(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use qontinui_runner_lib::accessibility::connections::{A11yConnections, Owner};

    use super::*;
    use crate::commands::accessibility::connect_explorer;
    use crate::config_storage::ConfigStorage;
    use crate::mcp::accessibility::fake::Desktop;
    use crate::step_executor::StepExecutor;

    #[test]
    fn test_step_type() {
        let handler = NativeAccessibilityHandler;
        assert_eq!(handler.step_type(), "native_accessibility");
        assert_eq!(handler.display_name(), "Native Accessibility");
    }

    /// The run's executors, as `LoopController` makes one per phase, over
    /// windows that every connection of `connections` sees.
    fn executor(connections: &A11yConnections, run_id: &str) -> StepExecutor {
        let mut executor = StepExecutor::new(
            crate::AppState::new_for_test(),
            Arc::new(tokio::sync::Mutex::new(ConfigStorage::new_degraded())),
        );
        // What `StepExecutor::with_app_handle` does with the app's registry.
        let own = Owner::Run(uuid::Uuid::new_v4().to_string());
        executor.a11y = Some(connections.hold_owner(own));
        executor.set_task_run_id(run_id.to_string());
        executor
    }

    fn step(action: &str, target: Option<&str>) -> ExecutionStepConfig {
        ExecutionStepConfig {
            step_type: "native_accessibility".to_string(),
            id: Some("step".to_string()),
            name: Some("step".to_string()),
            a11y_action: Some(action.to_string()),
            a11y_target: target.map(str::to_string),
            ..Default::default()
        }
    }

    fn click(target: Option<&str>) -> ExecutionStepConfig {
        ExecutionStepConfig {
            a11y_ref_id: Some("@e2".to_string()),
            ..step("click", target)
        }
    }

    async fn ok(executor: &StepExecutor, step: &ExecutionStepConfig) -> serde_json::Value {
        let (success, error, _, output) = executor.execute_single_step(step).await;
        assert!(success, "{error:?}");
        output.expect("a step that succeeded has output")
    }

    async fn error(executor: &StepExecutor, step: &ExecutionStepConfig) -> String {
        let (success, error, _, _) = executor.execute_single_step(step).await;
        assert!(!success);
        error.expect("a step that failed has an error")
    }

    /// The window the last capture of `executor`'s run read.
    async fn read_window(executor: &StepExecutor) -> String {
        let found = ok(executor, &step("query", None)).await;
        let name = &found["nodes"][0]["name"];
        name.as_str().expect("the window has a name").to_string()
    }

    fn registry() -> (Arc<Desktop>, A11yConnections) {
        let desktop = Desktop::new();
        let connections = desktop.connections(Arc::new(std::time::Instant::now));
        (desktop, connections)
    }

    #[tokio::test]
    async fn a_step_reads_its_own_target_while_the_explorer_is_connected_elsewhere() {
        let (_, connections) = registry();
        connect_explorer("A", &connections).await.unwrap();
        let run = executor(&connections, "run");
        ok(&run, &step("capture", Some("B"))).await;
        assert_eq!(read_window(&run).await, "B");

        connect_explorer("C", &connections).await.unwrap();
        ok(&run, &step("capture", None)).await;
        assert_eq!(read_window(&run).await, "B");
        let explorer = connections.lease_owner(&Owner::Explorer);
        let explorer = explorer.manager().await.unwrap();
        let connected = explorer.connected_target().unwrap();
        assert_eq!(connected.to_string(), "window 'C'");
    }

    #[tokio::test]
    async fn two_runs_do_not_share_refs() {
        let (desktop, connections) = registry();
        let a = executor(&connections, "run a");
        let b = executor(&connections, "run b");
        ok(&a, &step("capture", Some("A"))).await;
        ok(&b, &step("capture", Some("B"))).await;

        ok(&a, &click(None)).await;
        ok(&b, &click(None)).await;
        assert_eq!(desktop.log(), ["click A", "click B"]);
    }

    #[tokio::test]
    async fn a_second_capture_with_another_target_reads_that_target() {
        let (desktop, connections) = registry();
        let run = executor(&connections, "run");
        ok(&run, &step("capture", Some("A"))).await;
        // The same target again keeps the connection.
        ok(&run, &step("capture", Some("a"))).await;
        assert_eq!(desktop.log(), Vec::<String>::new());

        ok(&run, &step("capture", Some("B"))).await;
        assert_eq!(read_window(&run).await, "B");
        assert_eq!(desktop.log(), ["disconnect A"]);

        // Nothing of B is left to read after a target that is not there.
        let missing = error(&run, &step("capture", Some("Missing"))).await;
        assert!(missing.contains("Failed to connect"), "{missing}");
        let after = error(&run, &step("query", None)).await;
        assert!(after.contains("Not connected"), "{after}");
    }

    #[tokio::test]
    async fn a_connection_from_setup_is_used_in_verification() {
        let (desktop, connections) = registry();
        let setup = executor(&connections, "run");
        let verification = executor(&connections, "run");
        ok(&setup, &step("capture", Some("A"))).await;
        drop(setup);

        assert_eq!(read_window(&verification).await, "A");
        ok(&verification, &step("capture", None)).await;
        ok(&verification, &click(None)).await;
        assert_eq!(desktop.log(), ["click A"]);

        // The last executor of the run ends it.
        drop(verification);
        desktop.logged("disconnect A").await;
    }

    #[tokio::test]
    async fn an_action_on_another_target_than_the_captured_one_is_refused() {
        let (desktop, connections) = registry();
        let run = executor(&connections, "run");
        ok(&run, &step("capture", Some("A"))).await;

        for step in [
            click(Some("B")),
            step("query", Some("B")),
            step("ai_context", Some("B")),
        ] {
            let refused = error(&run, &step).await;
            assert!(refused.contains("window 'B'"), "{refused}");
            assert!(refused.contains("window 'A'"), "{refused}");
        }
        assert_eq!(desktop.log(), Vec::<String>::new());

        ok(&run, &click(Some("A"))).await;
        ok(&run, &click(Some("  "))).await;
        assert_eq!(desktop.log(), ["click A", "click A"]);
    }

    #[tokio::test]
    async fn an_unreadable_target_is_an_error() {
        let (_, connections) = registry();
        let run = executor(&connections, "run");
        let unreadable = error(&run, &step("capture", Some("pid:notanumber"))).await;
        assert!(unreadable.contains("Invalid PID"), "{unreadable}");
    }

    /// Hand-built tree: two buttons sharing a class, one with a distinct
    /// automation ID, plus a textbox. Built via serde because
    /// `UnifiedNode::default()` is test-only inside the lib crate.
    fn query_tree() -> qontinui_runner_lib::accessibility::model::UnifiedNode {
        serde_json::from_value(json!({
            "ref": "@e0",
            "role": "window",
            "name": "App",
            "children": [
                {
                    "ref": "@e1",
                    "role": "button",
                    "name": "Save",
                    "is_interactive": true,
                    "automation_id": "btn_save",
                    "class_name": "PushButton"
                },
                {
                    "ref": "@e2",
                    "role": "button",
                    "name": "Cancel",
                    "is_interactive": true,
                    "automation_id": "btn_cancel",
                    "class_name": "PushButton"
                },
                {
                    "ref": "@e3",
                    "role": "textbox",
                    "name": "Filename",
                    "is_interactive": true,
                    "automation_id": "txt_name",
                    "class_name": "Edit"
                }
            ]
        }))
        .expect("test tree deserializes")
    }

    fn query_refs(step: &ExecutionStepConfig) -> Vec<String> {
        let tree = query_tree();
        let builder = NativeAccessibilityHandler::build_query(step, QueryBuilder::new())
            .expect("query builds");
        builder
            .find_all(&tree)
            .into_iter()
            .map(|n| n.ref_id.clone())
            .collect()
    }

    #[test]
    fn test_build_query_by_automation_id_narrows() {
        let step = ExecutionStepConfig {
            a11y_query_automation_id: Some("btn_cancel".to_string()),
            ..Default::default()
        };
        assert_eq!(query_refs(&step), vec!["@e2"]);
    }

    #[test]
    fn test_build_query_by_class_name_narrows() {
        let step = ExecutionStepConfig {
            a11y_query_class_name: Some("PushButton".to_string()),
            ..Default::default()
        };
        assert_eq!(query_refs(&step), vec!["@e1", "@e2"]);
    }

    #[test]
    fn test_build_query_automation_id_and_class_name_combine() {
        let step = ExecutionStepConfig {
            a11y_query_class_name: Some("PushButton".to_string()),
            a11y_query_automation_id: Some("btn_save".to_string()),
            ..Default::default()
        };
        assert_eq!(query_refs(&step), vec!["@e1"]);

        // Mismatched pair → no results (filters are ANDed).
        let step = ExecutionStepConfig {
            a11y_query_class_name: Some("Edit".to_string()),
            a11y_query_automation_id: Some("btn_save".to_string()),
            ..Default::default()
        };
        assert!(query_refs(&step).is_empty());
    }

    #[test]
    fn test_build_query_combines_with_role() {
        let step = ExecutionStepConfig {
            a11y_query_role: Some("textbox".to_string()),
            a11y_query_class_name: Some("PushButton".to_string()),
            ..Default::default()
        };
        assert!(query_refs(&step).is_empty());
    }

    #[test]
    fn test_build_query_blank_filters_are_ignored() {
        let step = ExecutionStepConfig {
            a11y_query_role: Some("button".to_string()),
            a11y_query_automation_id: Some("   ".to_string()),
            a11y_query_class_name: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(query_refs(&step), vec!["@e1", "@e2"]);
    }

    #[test]
    fn test_build_query_does_not_trim_automation_id() {
        // Non-blank values are matched exactly as given: padding is part of
        // the value, so it does not match the unpadded id.
        let step = ExecutionStepConfig {
            a11y_query_automation_id: Some("  txt_name ".to_string()),
            ..Default::default()
        };
        assert!(query_refs(&step).is_empty());

        let step = ExecutionStepConfig {
            a11y_query_automation_id: Some("txt_name".to_string()),
            ..Default::default()
        };
        assert_eq!(query_refs(&step), vec!["@e3"]);
    }

    #[test]
    fn test_build_query_blank_label_is_ignored() {
        let step = ExecutionStepConfig {
            a11y_query_role: Some("button".to_string()),
            a11y_query_label: Some("  ".to_string()),
            ..Default::default()
        };
        assert_eq!(query_refs(&step), vec!["@e1", "@e2"]);
    }

    #[test]
    fn test_build_query_non_blank_label_is_matched() {
        let step = ExecutionStepConfig {
            a11y_query_label: Some("Cancel".to_string()),
            ..Default::default()
        };
        assert_eq!(query_refs(&step), vec!["@e2"]);
    }

    #[test]
    fn test_build_query_unknown_role_errors() {
        let step = ExecutionStepConfig {
            a11y_query_role: Some("not_a_role".to_string()),
            a11y_query_automation_id: Some("btn_save".to_string()),
            ..Default::default()
        };
        let err = NativeAccessibilityHandler::build_query(&step, QueryBuilder::new())
            .err()
            .expect("unknown role must fail");
        assert_eq!(
            err,
            "Unknown accessibility role: 'not_a_role'. \
             Use snake_case role names (e.g. 'button', 'textbox')."
        );
    }
}
