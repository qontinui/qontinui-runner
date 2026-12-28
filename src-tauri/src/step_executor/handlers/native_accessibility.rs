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
//! Once the run has read a second target, `click`, `type` and `focus` must name
//! the target their ref belongs to.

use async_trait::async_trait;
use serde_json::json;
use tracing::{debug, info};

use super::{HandlerContext, StepHandler, StepHandlerResult};
use crate::step_executor::ExecutionStepConfig;
use qontinui_runner_lib::accessibility::connections::RunConnection;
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

/// [`check_connected`] for a step that acts on a ref. Every capture numbers its
/// refs from the start, so once the run has read a second target, a ref alone
/// could mean an element of either.
fn check_ref_target(step: &ExecutionStepConfig, mgr: &AccessibilityManager) -> Result<(), String> {
    check_connected(step, mgr)?;
    match mgr.connected_target() {
        Some(connected) if mgr.has_moved() && named_target(step)?.is_none() => Err(format!(
            "This run has captured more than one target and is now connected to {}. \
             Put 'a11y_target' on this step to say which target its ref belongs to.",
            connected
        )),
        _ => Ok(()),
    }
}

/// What a capture that names no target reads while the run is not connected:
/// the desktop, unless the run asked for another target and could not reach it.
/// Later steps would then work on the wrong tree.
fn default_target(mgr: &AccessibilityManager) -> Result<ConnectionTarget, String> {
    match mgr.requested_target() {
        Some(target) if !target.is_same_as(&ConnectionTarget::Desktop) => Err(format!(
            "This step names no target, and the run could not reach {}",
            target
        )),
        _ => Ok(ConnectionTarget::Desktop),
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
        connection: &RunConnection,
    ) -> StepHandlerResult {
        let named = match named_target(step) {
            Ok(named) => named,
            Err(e) => return StepHandlerResult::failure(e),
        };

        let Ok(lease) = connection.lease() else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        let Ok(mut mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };

        let max_depth = step.a11y_max_depth;
        let include_hidden = step.a11y_include_hidden.unwrap_or(false);

        // A step that names no target stays where the run is connected.
        let target = named.or_else(|| mgr.connected_target().cloned());
        let target = match target.map_or_else(|| default_target(&mgr), Ok) {
            Ok(target) => target,
            Err(e) => return StepHandlerResult::failure(e),
        };
        let captured = mgr
            .capture_target(
                target,
                DEFAULT_CONNECT_TIMEOUT_MS,
                max_depth,
                include_hidden,
            )
            .await;

        match captured {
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
            Err(e) => StepHandlerResult::failure(format!("{:#}", e)),
        }
    }

    async fn action_click(
        &self,
        step: &ExecutionStepConfig,
        connection: &RunConnection,
    ) -> StepHandlerResult {
        let ref_id = match step.a11y_ref_id.as_deref() {
            Some(r) => r,
            None => {
                return StepHandlerResult::failure(
                    "Missing 'a11y_ref_id' — click requires a ref ID (e.g. \"@e3\")",
                )
            }
        };

        let Ok(lease) = connection.lease() else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_ref_target(step, &mgr) {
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
        connection: &RunConnection,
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

        let Ok(lease) = connection.lease() else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_ref_target(step, &mgr) {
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
        connection: &RunConnection,
    ) -> StepHandlerResult {
        let ref_id = match step.a11y_ref_id.as_deref() {
            Some(r) => r,
            None => {
                return StepHandlerResult::failure(
                    "Missing 'a11y_ref_id' — focus requires a ref ID (e.g. \"@e2\")",
                )
            }
        };

        let Ok(lease) = connection.lease() else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        let Ok(mgr) = lease.manager().await else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
        if let Err(e) = check_ref_target(step, &mgr) {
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
        connection: &RunConnection,
    ) -> StepHandlerResult {
        let Ok(lease) = connection.lease() else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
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
        connection: &RunConnection,
    ) -> StepHandlerResult {
        let Ok(lease) = connection.lease() else {
            return StepHandlerResult::failure(RUN_ENDED);
        };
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

    use qontinui_runner_lib::accessibility::connections::{A11yConnections, RunScope};

    use super::*;
    use crate::commands::accessibility::connect_explorer;
    use crate::config_storage::ConfigStorage;
    use crate::mcp::accessibility::fake::Desktop;
    use crate::step_executor::{share_a11y_run, StepExecutor};

    #[test]
    fn test_step_type() {
        let handler = NativeAccessibilityHandler;
        assert_eq!(handler.step_type(), "native_accessibility");
        assert_eq!(handler.display_name(), "Native Accessibility");
    }

    /// An executor of `run`, as `LoopController` makes one per phase. All of
    /// them carry the same task run id, which must not matter.
    fn executor(run: &RunScope) -> StepExecutor {
        let mut executor = StepExecutor::new(
            crate::AppState::new_for_test(),
            Arc::new(tokio::sync::Mutex::new(ConfigStorage::new_degraded())),
        );
        executor.set_task_run_id("run".to_string());
        executor.set_a11y(Some(run.connection()));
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

    /// A step that acts on the button of the window.
    fn act(action: &str, target: Option<&str>) -> ExecutionStepConfig {
        ExecutionStepConfig {
            a11y_ref_id: Some("@e2".to_string()),
            ..step(action, target)
        }
    }

    fn click(target: Option<&str>) -> ExecutionStepConfig {
        act("click", target)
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
        let scope = connections.start_run();
        let run = executor(&scope);
        ok(&run, &step("capture", Some("B"))).await;
        assert_eq!(read_window(&run).await, "B");

        connect_explorer("C", &connections).await.unwrap();
        ok(&run, &step("capture", None)).await;
        assert_eq!(read_window(&run).await, "B");
        let explorer = connections.explorer();
        let explorer = explorer.manager().await.unwrap();
        let connected = explorer.connected_target().unwrap();
        assert_eq!(connected.to_string(), "window 'C'");
    }

    #[tokio::test]
    async fn two_runs_do_not_share_refs() {
        let (desktop, connections) = registry();
        let (scope_a, scope_b) = (connections.start_run(), connections.start_run());
        let (a, b) = (executor(&scope_a), executor(&scope_b));
        ok(&a, &step("capture", Some("A"))).await;
        ok(&b, &step("capture", Some("B"))).await;

        ok(&a, &click(None)).await;
        ok(&b, &click(None)).await;
        assert_eq!(desktop.log(), ["click A", "click B"]);
    }

    #[tokio::test]
    async fn a_second_capture_with_another_target_reads_that_target() {
        let (desktop, connections) = registry();
        let scope = connections.start_run();
        let run = executor(&scope);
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
    async fn two_loops_with_one_run_id_leave_each_other_alone() {
        let (desktop, connections) = registry();
        let (stopped, resumed) = (connections.start_run(), connections.start_run());
        let (old, new) = (executor(&stopped), executor(&resumed));
        ok(&old, &step("capture", Some("A"))).await;
        ok(&new, &step("capture", Some("B"))).await;
        assert_eq!(read_window(&old).await, "A");

        // The stopped loop winds down after the resumed one has captured.
        drop((old, stopped));
        desktop.logged("disconnect A").await;
        ok(&new, &click(None)).await;
        assert_eq!(desktop.log(), ["disconnect A", "click B"]);
    }

    #[tokio::test]
    async fn a_ref_needs_a_target_once_the_run_has_moved() {
        let (desktop, connections) = registry();
        let scope = connections.start_run();
        let run = executor(&scope);
        let type_text = |target| ExecutionStepConfig {
            a11y_text: Some("hello".to_string()),
            ..act("type", target)
        };
        ok(&run, &step("capture", Some("A"))).await;
        ok(&run, &click(None)).await;

        ok(&run, &step("capture", Some("B"))).await;
        for step in [
            click(None),
            click(Some(" ")),
            type_text(None),
            act("focus", None),
        ] {
            let refused = error(&run, &step).await;
            assert!(refused.contains("window 'B'"), "{refused}");
            assert!(refused.contains("'a11y_target'"), "{refused}");
        }
        // These use no ref.
        ok(&run, &step("query", None)).await;
        ok(&run, &step("ai_context", None)).await;

        ok(&run, &click(Some("B"))).await;
        ok(&run, &type_text(Some("B"))).await;
        let log = ["click A", "disconnect A", "click B", "type hello into B"];
        assert_eq!(desktop.log(), log);
    }

    #[tokio::test]
    async fn an_application_that_restarted_can_be_captured_again() {
        let (desktop, connections) = registry();
        let scope = connections.start_run();
        let run = executor(&scope);
        ok(&run, &step("capture", Some("A"))).await;

        desktop.restart_applications();
        ok(&run, &step("capture", Some("A"))).await;
        // It is the same target, so its refs still need none.
        ok(&run, &click(None)).await;
        assert_eq!(desktop.log(), ["disconnect A", "click A"]);

        // Also for a capture that stays where the run is connected.
        desktop.restart_applications();
        ok(&run, &step("capture", None)).await;
        assert_eq!(read_window(&run).await, "A");
        assert_eq!(desktop.log()[2..], ["disconnect A"]);

        // If it does not come back, the error tells both.
        desktop.restart_applications();
        desktop.close("A");
        let closed = error(&run, &step("capture", None)).await;
        assert!(closed.contains("no window for"), "{closed}");
        assert!(closed.contains("A could not be read"), "{closed}");
    }

    #[tokio::test]
    async fn a_window_that_cannot_be_read_is_tried_only_once_more() {
        let (desktop, connections) = registry();
        let scope = connections.start_run();
        let run = executor(&scope);
        let broken = step("capture", Some("Broken"));
        for disconnects in [0, 1] {
            let unread = error(&run, &broken).await;
            assert!(unread.starts_with("Capture failed"), "{unread}");
            assert_eq!(desktop.log(), vec!["disconnect Broken"; disconnects]);
        }
    }

    #[tokio::test]
    async fn the_phases_of_a_run_share_its_connection() {
        let (desktop, connections) = registry();
        // Each starts with a connection of its own, as in the app.
        let phase = || {
            let mut executor = StepExecutor::new(
                crate::AppState::new_for_test(),
                Arc::new(tokio::sync::Mutex::new(ConfigStorage::new_degraded())),
            );
            executor.set_a11y(Some(connections.run_connection()));
            executor
        };
        let (mut setup, mut verification, mut completion) = (phase(), phase(), phase());
        let scope = connections.start_run();
        share_a11y_run(&scope, &mut setup, Some(&mut verification), &mut completion);

        ok(&setup, &step("capture", Some("A"))).await;
        for later in [&verification, &completion] {
            assert_eq!(read_window(later).await, "A");
        }
        drop(scope);
        desktop.logged("disconnect A").await;
        for late in [&setup, &verification, &completion] {
            assert_eq!(error(late, &step("query", None)).await, RUN_ENDED);
        }
    }

    #[tokio::test]
    async fn a_capture_without_a_target_does_not_fall_back_to_the_desktop() {
        let (_, connections) = registry();
        let scope = connections.start_run();
        let run = executor(&scope);
        ok(&run, &step("capture", None)).await;
        assert_eq!(read_window(&run).await, "Desktop");

        ok(&run, &step("capture", Some("A"))).await;
        error(&run, &step("capture", Some("Missing"))).await;
        for _ in 0..2 {
            let refused = error(&run, &step("capture", None)).await;
            assert!(refused.contains("window 'Missing'"), "{refused}");
        }
        ok(&run, &step("capture", Some("A"))).await;
        ok(&run, &step("capture", None)).await;
        assert_eq!(read_window(&run).await, "A");
    }

    #[tokio::test]
    async fn a_connection_from_setup_is_used_in_verification() {
        let (desktop, connections) = registry();
        let scope = connections.start_run();
        let (setup, verification) = (executor(&scope), executor(&scope));
        ok(&setup, &step("capture", Some("A"))).await;
        drop(setup);

        assert_eq!(read_window(&verification).await, "A");
        ok(&verification, &step("capture", None)).await;
        ok(&verification, &click(None)).await;
        assert_eq!(desktop.log(), ["click A"]);

        // It ends with the run, though an executor is left.
        drop(scope);
        desktop.logged("disconnect A").await;
        let late = error(&verification, &step("capture", Some("A"))).await;
        assert_eq!(late, RUN_ENDED);
    }

    #[tokio::test]
    async fn an_action_on_another_target_than_the_captured_one_is_refused() {
        let (desktop, connections) = registry();
        let scope = connections.start_run();
        let run = executor(&scope);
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
        let scope = connections.start_run();
        let run = executor(&scope);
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
