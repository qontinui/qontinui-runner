//! Request/response types for UI Bridge handlers.
//!
//! Extracted from the original monolithic ui_bridge.rs. Types that are
//! tightly coupled to a single handler family live in that submodule
//! (e.g. `ActionQueryParams` in `elements.rs`); only the broadly shared
//! top-level request types live here.

use serde::{Deserialize, Serialize};

use crate::mcp::envelope::RequestHints;
use qontinui_types::refusal::{NextAction, NextActionKind};

/// Request to execute an action on an element
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UIBridgeActionRequest {
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) params: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) wait_options: Option<serde_json::Value>,
    /// Optional opt-in detector: when set, the handler takes a discover
    /// snapshot before and after the action and reports whether the DOM
    /// element graph changed. Lets callers detect "click had no effect"
    /// silent no-ops (e.g. clicking a disabled-but-hit-testable button).
    ///
    /// Accepts either a bool (`expectChange: true`, uses defaults) or an
    /// object: `{ "settleMs": 250 }` to control the post-action settle
    /// delay before the second snapshot.
    #[serde(default)]
    pub(crate) expect_change: Option<serde_json::Value>,
    /// Capture any extra top-level fields. The SDK's listed request fields
    /// (`verifyEffect`, `requestId`, ...) are hoisted onto the action envelope;
    /// the rest (e.g., targetPosition, text, clear) are merged into params for
    /// actions that accept flat format — `action_wire::control_element_action`.
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}

impl RequestHints for UIBridgeActionRequest {
    fn shape_error_suggestions() -> Option<Vec<String>> {
        Some(vec![
            "Required field: `action` (string). \
             Optional: `params` (object), `waitOptions` (object), `expectChange` (bool or object)."
                .to_string(),
            "Use the element's advertised actions. Common values: click, type, hover, \
             scroll, focus, blur, clear, select, setValue."
                .to_string(),
        ])
    }
    fn shape_error_data() -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "allowedActions": crate::mcp::ui_bridge::elements::SUPPORTED_ACTION_NAMES
        }))
    }
}

/// Request to execute an action on a component.
///
/// Accepts BOTH the wrapped shape `{"params":{...}}` and the bare shape the
/// action's own `paramSchema` advertises (`{"layoutId":"single"}`). Flat
/// top-level keys are captured via `#[serde(flatten)] extra` and merged into
/// `params` by [`Self::merged_params`] — the same predictable "the schema IS
/// the contract" handling the element-action route already uses
/// (`UIBridgeActionRequest.extra` + the merge in `elements.rs`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UIBridgeComponentActionRequest {
    #[serde(default)]
    pub(crate) params: Option<serde_json::Value>,
    /// Capture any extra top-level fields (the bare `{"layoutId":"single"}`
    /// shape) so they can be merged into `params`.
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}

impl UIBridgeComponentActionRequest {
    /// Resolve the effective params object, merging any flat top-level keys
    /// (`extra`) into an explicit `params` object. Explicit `params` wins on
    /// key collision (`.entry(k).or_insert(v)`), mirroring the element-action
    /// merge precedence in `elements.rs`.
    pub(crate) fn merged_params(self) -> Option<serde_json::Value> {
        if self.extra.is_empty() {
            return self.params;
        }
        let mut base = match self.params {
            Some(serde_json::Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        for (k, v) in self.extra {
            base.entry(k).or_insert(v);
        }
        Some(serde_json::Value::Object(base))
    }
}

impl RequestHints for UIBridgeComponentActionRequest {}

/// The discovery filters, in the nested `{"options": {...}}` spelling.
///
/// This is the shape the SDK itself uses and the shape the runner's own
/// internal sweeps send over IPC (`json!({"options": {"interactiveOnly":
/// false}})` in `elements.rs` and `recovery_executor.rs`), where it IS
/// honoured. The HTTP request struct did not have an `options` field at all,
/// so an `options` body deserialized to all-`None` and the handler forwarded
/// nulls — the filters were silently dropped:
///
/// ```text
/// {}                                                          -> 122 elements
/// {"options":{"includeHidden":true,"interactiveOnly":false}}  -> 122  (ignored)
/// {"includeHidden":true,"interactiveOnly":false}              -> 208
/// ```
///
/// Two grammars for one concept, one of them silently inert. Two independent
/// agents hit this while measuring something else, so it actively produced
/// wrong measurements. Both spellings are now accepted.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UIBridgeDiscoveryOptions {
    #[serde(default)]
    pub(crate) root: Option<String>,
    #[serde(default, alias = "interactive_only")]
    pub(crate) interactive_only: Option<bool>,
    #[serde(default, alias = "include_hidden")]
    pub(crate) include_hidden: Option<bool>,
    #[serde(default)]
    pub(crate) limit: Option<u32>,
    #[serde(default)]
    pub(crate) types: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) selector: Option<String>,
    /// Accepted here too so a caller that puts everything in `options` is not
    /// half-honoured. `force` is a meta-flag rather than a filter, so a
    /// top-level spelling still wins.
    #[serde(default)]
    pub(crate) force: Option<bool>,
}

/// Discovery options request.
///
/// Accepts the filters either at the top level or nested under `options`
/// (see [`UIBridgeDiscoveryOptions`]). Where a field appears in BOTH, the
/// top-level value wins — it is the more specific spelling and the one
/// existing callers already use, so adding `options` support cannot change
/// what an existing request resolves to.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UIBridgeDiscoveryRequest {
    #[serde(default)]
    pub(crate) root: Option<String>,
    #[serde(default, alias = "interactive_only")]
    pub(crate) interactive_only: Option<bool>,
    #[serde(default, alias = "include_hidden")]
    pub(crate) include_hidden: Option<bool>,
    #[serde(default)]
    pub(crate) limit: Option<u32>,
    #[serde(default)]
    pub(crate) types: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) selector: Option<String>,
    /// When true, drop the registry's cached id/label entries and rebuild
    /// from the live DOM before returning. Workaround for React components
    /// that swap visible button text via state — the registry stamps a
    /// label at first registration and the existing per-element early-return
    /// in the auto-register scanner never re-derives it on subsequent scans.
    #[serde(default)]
    pub(crate) force: Option<bool>,
    /// The nested spelling. Merged by [`UIBridgeDiscoveryRequest::resolve`].
    #[serde(default)]
    pub(crate) options: Option<UIBridgeDiscoveryOptions>,
}

impl UIBridgeDiscoveryRequest {
    /// Collapse the two spellings into the single set of filters the IPC
    /// payload is built from. Top-level wins over `options` field by field.
    pub(crate) fn resolve(&self) -> UIBridgeDiscoveryOptions {
        let nested = self.options.as_ref();
        UIBridgeDiscoveryOptions {
            root: self
                .root
                .clone()
                .or_else(|| nested.and_then(|o| o.root.clone())),
            interactive_only: self
                .interactive_only
                .or_else(|| nested.and_then(|o| o.interactive_only)),
            include_hidden: self
                .include_hidden
                .or_else(|| nested.and_then(|o| o.include_hidden)),
            limit: self.limit.or_else(|| nested.and_then(|o| o.limit)),
            types: self
                .types
                .clone()
                .or_else(|| nested.and_then(|o| o.types.clone())),
            selector: self
                .selector
                .clone()
                .or_else(|| nested.and_then(|o| o.selector.clone())),
            force: self.force.or_else(|| nested.and_then(|o| o.force)),
        }
    }

    /// Build the `discover` IPC hop's `options` object and `force` flag from
    /// the raw HTTP body.
    ///
    /// The body is forwarded WHOLE, the way `ui_bridge_find_handler` forwards
    /// `find`'s: the SDK's `FindRequest` is the contract for both routes, so a
    /// filter this struct does not name (`includeMedia`, `includeContent`,
    /// `contentOnly`, `text`, `role`, `label`, `testId`, …) is carried through
    /// by identity rather than dropped. Narrowing the payload to the six typed
    /// keys is what made `discover` unable to see registered media at all.
    ///
    /// The keys this struct DOES name keep the grammar [`Self::resolve`] gives
    /// them — top-level beats `options`, snake_case folds to camelCase — and an
    /// unset one is OMITTED rather than sent as `null`, so the frontend's
    /// `includeHidden: true` default (`withIncludeHiddenDefault`, which also
    /// treats a `null` as unset) is what the SDK sees for an unset flag rather
    /// than a `null` it would read as false. Untyped keys follow the same precedence:
    /// nested first, then top-level over it. `force` is a meta-flag about
    /// registry state, so it travels beside `options`, never inside it.
    pub(crate) fn discover_ipc_request(
        body: &serde_json::Value,
    ) -> Result<(serde_json::Map<String, serde_json::Value>, bool), serde_json::Error> {
        /// Keys resolved through the typed struct (both spellings), plus the
        /// `options` wrapper itself. Everything else is forwarded verbatim.
        const TYPED_KEYS: &[&str] = &[
            "root",
            "interactiveOnly",
            "interactive_only",
            "includeHidden",
            "include_hidden",
            "limit",
            "types",
            "selector",
            "force",
            "options",
        ];

        let typed: Self = serde_json::from_value(body.clone())?;
        let resolved = typed.resolve();

        let mut options = serde_json::Map::new();
        let untyped = |map: &serde_json::Map<String, serde_json::Value>| {
            map.iter()
                .filter(|(k, _)| !TYPED_KEYS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        };
        if let Some(serde_json::Value::Object(nested)) = body.get("options") {
            options.extend(untyped(nested));
        }
        if let serde_json::Value::Object(top) = body {
            options.extend(untyped(top));
        }

        let mut put = |key: &str, value: Option<serde_json::Value>| {
            if let Some(v) = value {
                options.insert(key.to_string(), v);
            }
        };
        put("root", resolved.root.map(Into::into));
        put("interactiveOnly", resolved.interactive_only.map(Into::into));
        put("includeHidden", resolved.include_hidden.map(Into::into));
        put("limit", resolved.limit.map(Into::into));
        put("types", resolved.types.map(Into::into));
        put("selector", resolved.selector.map(Into::into));

        Ok((options, resolved.force.unwrap_or(false)))
    }
}

/// Request to start UI Bridge exploration
#[derive(Debug, Deserialize)]
pub struct StartUIBridgeExplorationRequest {
    /// Target type: "web", "desktop", or "mobile"
    #[serde(default = "default_target_type")]
    pub target_type: String,
    /// Connection URL for the target application
    pub connection_url: String,
    /// Maximum navigation depth (default: 2)
    #[serde(default)]
    pub max_depth: Option<i32>,
    /// Maximum elements per page (default: 20)
    #[serde(default)]
    pub max_elements_per_page: Option<i32>,
    /// Maximum total elements to explore (default: 100)
    #[serde(default)]
    pub max_total_elements: Option<i32>,
    /// Delay between actions in milliseconds (default: 500)
    #[serde(default)]
    pub action_delay_ms: Option<i32>,
    /// Keywords in element text/id to skip
    #[serde(default)]
    pub blocked_keywords: Option<Vec<String>>,
    /// Keywords that are always safe to interact with
    #[serde(default)]
    pub safe_keywords: Option<Vec<String>>,
    /// CSS selectors to skip
    #[serde(default)]
    pub blocked_selectors: Option<Vec<String>>,
    /// Whether to capture screenshots (default: false)
    #[serde(default)]
    pub capture_screenshots: Option<bool>,
    /// Whether to run state discovery on results (default: true)
    #[serde(default)]
    pub run_state_discovery: Option<bool>,
}

pub(crate) fn default_target_type() -> String {
    "web".to_string()
}

/// Request to write to the clipboard
#[derive(Debug, Deserialize)]
pub struct ClipboardWriteRequest {
    pub text: String,
    #[serde(default)]
    pub html: Option<String>,
}

/// Request for getting UI Bridge exploration status
#[derive(Debug, Deserialize)]
pub struct UIBridgeExplorationStatusRequest {
    pub job_id: Option<String>,
}

/// Request for discovering states from render logs
#[derive(Debug, Deserialize)]
pub struct DiscoverStatesRequest {
    /// Array of DOM snapshot render log entries
    pub render_logs: Vec<serde_json::Value>,
}

// ============================================================================
// Structured Error Taxonomy
// ============================================================================

/// Machine-readable error codes for UI Bridge operations.
/// Enables AI agents to match on error type rather than parsing strings.
///
/// This is the ONLY declaration of the vocabulary. The GraphQL surface
/// (`graphql::types::UiBridgeErrorCode`, published in `graphql/schema.graphql`)
/// is a re-export of this very type via the `async_graphql::Enum` derive, so a
/// variant added here reaches GraphQL clients with no second list to update.
/// The GraphQL value names and the serde wire names are both
/// SCREAMING_SNAKE_CASE; `ui_bridge_error_code_graphql_names_equal_serde_wire_names`
/// (`graphql/schema.rs`) pins that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, async_graphql::Enum)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[graphql(rename_items = "SCREAMING_SNAKE_CASE")]
pub enum UiBridgeErrorCode {
    // Transport errors
    Timeout,
    CircuitBreakerOpen,
    ConcurrencyLimitReached,
    FrontendUnresponsive,
    FrontendNotReady,
    /// The **native** event loop has stopped pumping messages, so anything
    /// that must be *dispatched* to it — `window.close()`, `AppHandle::exit`,
    /// every window getter, `eval` from off-thread — silently queues instead
    /// of running.
    ///
    /// Deliberately distinct from [`Self::FrontendNotReady`] and
    /// [`Self::FrontendUnresponsive`], and the distinction is the whole point
    /// of the variant: in this failure the frontend is typically **fine**
    /// (WebView2 services `fetch` out-of-process, so the UI Bridge pong keeps
    /// arriving) and it is the Win32 host loop that is wedged. A caller that
    /// cannot tell the two apart retries a readiness wait that will never
    /// succeed. Produced by the close door in `page.rs` off
    /// `health_monitor::ui_thread_pumping`; see plan
    /// `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 3.
    EventLoopUnresponsive,
    WindowNotFound,
    // Element targeting errors
    ElementNotFound,
    ElementNotVisible,
    ElementNotEnabled,
    ElementStale,
    /// The element is registered but has no DOM node to read — ui-bridge's
    /// shared design runtime (`DesignRequestError`, code `NO_DOM_REFERENCE`)
    /// refuses to answer design data for it rather than reading nothing. The
    /// registry is out of step with the page, so the remedy is to resnapshot.
    NoDomReference,
    // Action errors
    ActionFailed,
    /// The frontend gave up waiting for a condition before it could act —
    /// ui-bridge's canonical `UB-ACTION-TIMEOUT`, today the root-width lock a
    /// responsive capture or a viewport constraint waits on (`budgetMs`) while
    /// another capture holds it. Nothing was changed; the wait is retryable,
    /// which is why the inner-failure status is 503, not 400.
    ActionTimeout,
    /// The frontend refused the action before running it — ui-bridge's
    /// canonical `UB-ACTION-REJECTED`, today a root-width mutation asked for
    /// while another runs synchronously. The request was well formed and the
    /// page is in a conflicting state, hence 409.
    ActionRejected,
    /// The requested action name is not in the element's advertised
    /// `actions` list. Issued pre-IPC by `ui_bridge_execute_action_handler`
    /// so the caller gets a flat HTTP 400 with the supported-action list in
    /// `context.supported_actions` BEFORE the Phase 5 RecoveryExecutor can
    /// synthesize a misleading `recovered:true` success against a side-action.
    /// Loop iter-2 item 2 — mirrors the post-recovery contract-violation
    /// branch's `data.code = "ACTION_NOT_SUPPORTED"` shape so callers see a
    /// consistent envelope on both pre-IPC and post-recovery rejection.
    ActionNotSupported,
    // Assertion errors
    AssertionFailed,
    UnknownAssertionType,
    // Request-shape errors (rejected upstream of any IPC/recovery flow)
    InvalidRequest,
    /// A request field is present but has the wrong shape / wrong name.
    /// Issued specifically for per-action param-name validation (loop B
    /// iter 2 — runner-side analogue of ui-bridge PR #33's SDK-boundary
    /// `WRONG_TYPE_PARAM` gate). Carries a `didYouMean` recovery hint in
    /// `context` so callers can self-correct without a round-trip.
    InvalidParam,
    /// A required request field is missing. Sibling of [`InvalidParam`]
    /// for the "field absent" case. The runner emits this for
    /// `{action:"type", params:{}}` (no `text`, no `value`) so callers
    /// get a deterministic 400 instead of a recovered no-op via the
    /// LLM fallback.
    MissingParam,
    /// The `state` parameter on a `wait-for-element-state` request is not
    /// one of the recognised enum values. The list is not repeated here —
    /// `intents::ALLOWED_STATES` is the single source of truth, and a prose
    /// copy is exactly how this drifted past the ui-bridge #144
    /// `disabled`/`ariaDisabled` split.
    /// Issued as a flat HTTP 400 with `context.allowed_states: [...]` so
    /// callers can self-correct without parsing prose. Loop iter-2 item 3 —
    /// mirrors the `tab/activate` -> `knownTabs` and the action-name gate's
    /// envelope shape.
    ///
    /// Also what a request answers when a step it depends on has not run:
    /// ui-bridge's `NO_BASELINE` (`design/evaluate/diff` before
    /// `design/evaluate/baseline`) reads back as this code, at 400 with
    /// `fix_request`, since the caller fixes it by running the missing step.
    InvalidState,
    /// The `tabId` on a `tab/activate` request is not in the static
    /// `VALID_TAB_IDS` registry. Issued as a flat HTTP 400 with
    /// `context.knownTabs: [...]` so callers can self-correct without
    /// parsing prose. Loop iter-3 item 1 — previously the rejection
    /// envelope had `error_detail = None`, so `error_detail.code` came
    /// back as `null` even though the `error` prose and `data.knownTabs`
    /// payload were present. Now the machine-readable code lives in
    /// `error_detail.code = "INVALID_TAB_ID"` to match the rest of the
    /// envelope taxonomy.
    InvalidTabId,
    // ── Typed frontend handler codes ────────────────────────────────────────
    //
    // These are NOT invented here. They are the `code` a frontend handler
    // already sets on the `Error` it throws (`terminalKeySequence.ts`,
    // `terminalTextPayload.ts`, `terminalScrollbackParams.ts`,
    // `TerminalBridgeProxies.tsx`, `use-discovered-specs.ts`), and until
    // iteration 26 the runner threw every one of them away.
    //
    // What the wire carried instead, measured live:
    //
    //   {"code":"ACTION_FAILED",
    //    "error":"SEND_KEYS_INVALID: 'modifiers' for key 'c' must be …",
    //    "error_detail":{"code":"ACTION_FAILED","recovery":"RESNAPSHOT"}}
    //
    // `classify_transport_error` recognised none of these messages, fell
    // through to `InternalError`, and `elements.rs::as_action_failure` re-coded
    // that fallthrough to `ActionFailed` with `recovery: RESNAPSHOT`. So a
    // caller could not tell "your payload was malformed" from "the terminal
    // died" without string-matching prose, which is the exact thing a
    // machine-readable code exists to prevent — and `RESNAPSHOT` cannot fix
    // either one.
    //
    // Naming them here is what lets the handler's choice be READ rather than
    // discarded, over BOTH carriers: `typed_frontend_code_by_name` reads the
    // `code` field SDK 0.24 hoists onto an action result, and
    // `typed_frontend_code` reads the `"<CODE>: "` message prefix for the
    // paths that carry no such field (the generic IPC catch in
    // `useUIBridgeEventHandler` forwards `error.message` alone). Either way
    // the classifier returns the typed code, `as_action_failure` leaves a
    // classified detail alone, and the envelope middleware's rule 4 promotes
    // it into the top-level `code`. One code, both fields.
    /// `sendKeys`' `keys` payload was not translatable to a PTY sequence.
    /// Caller-payload error: the identical request will fail identically, so
    /// the next action is `fix_request`.
    SendKeysInvalid,
    /// `writeToTerminal`'s `text` was not a string.
    WriteTextInvalid,
    /// `pasteText`'s `text` was not a string.
    PasteTextInvalid,
    /// `getScrollback`'s `maxLines` was not a positive integer.
    ScrollbackMaxLinesInvalid,
    /// A view-only action (`focus` / `blur`) was asked of a pane with no
    /// mounted terminal view. NOT a payload error — the request is well
    /// formed and the remedy is to bring the pane on screen, which is why it
    /// carries `scroll_into_view` rather than `fix_request`.
    TerminalNoMountedView,
    /// A fetch the frontend makes on the caller's behalf failed upstream —
    /// today the runtime spec loader's `GET /apps/{app}/spec/list`. The
    /// caller's request was fine and the runner is fine; a DEPENDENCY
    /// answered badly, which is a 502, never a 400. See
    /// `request.rs::status_for_inner_failure`.
    UpstreamFetchFailed,
    // System errors
    InternalError,
}

/// Structured error with machine-readable code and a typed next action.
///
/// `recovery` is the shared [`NextAction`] from `qontinui_types::refusal` —
/// the same vocabulary every Qontinui refusal names its next step in — so the
/// envelope middleware can lift it verbatim into the response's `refusal`
/// (`crate::mcp::refusal_envelope`). On the wire it is
/// `{"kind": "<snake_case NextActionKind>", "retry_after_s"?: n}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiBridgeError {
    pub code: UiBridgeErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<NextAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
}

impl UiBridgeError {
    pub fn timeout(duration_ms: u64) -> Self {
        Self {
            code: UiBridgeErrorCode::Timeout,
            message: format!("UI Bridge request timed out after {}ms", duration_ms),
            recovery: Some(NextAction::retry_after_ms(1000)),
            context: Some(serde_json::json!({"timeout_ms": duration_ms})),
        }
    }

    pub fn circuit_breaker_open() -> Self {
        Self {
            code: UiBridgeErrorCode::CircuitBreakerOpen,
            message: "UI Bridge temporarily unavailable (circuit breaker open)".to_string(),
            recovery: Some(NextAction::retry_later(None)),
            context: None,
        }
    }

    pub fn concurrency_limit() -> Self {
        Self {
            code: UiBridgeErrorCode::ConcurrencyLimitReached,
            message: "UI Bridge concurrency limit reached (timeout acquiring permit)".to_string(),
            recovery: Some(NextAction::retry_after_ms(500)),
            context: None,
        }
    }

    pub fn window_not_found() -> Self {
        Self {
            code: UiBridgeErrorCode::WindowNotFound,
            message: "Main webview window not found".to_string(),
            recovery: Some(NextAction::new(NextActionKind::NoneTerminal)),
            context: None,
        }
    }

    pub fn element_not_found(selector: &str) -> Self {
        Self {
            code: UiBridgeErrorCode::ElementNotFound,
            message: format!("No element found matching criteria {}", selector),
            recovery: Some(NextAction::new(NextActionKind::Resnapshot)),
            context: Some(serde_json::json!({"selector": selector})),
        }
    }

    /// Reject an unknown action name BEFORE any IPC / RecoveryExecutor flow
    /// can synthesize a misleading success. Mirrors the `tab/activate` ->
    /// `knownTabs` prior art: the context carries the accepted-action list so
    /// callers can self-correct without an extra round-trip.
    ///
    /// `accepted` is `element_id`'s own list (built-ins it advertises plus its
    /// registered custom actions), not the global one. The context gains
    /// `didYouMean` and `paramsHint` when a synonym or a spelling-only fix the
    /// element accepts exists (see [`super::action_vocabulary`]), following
    /// `type_param_invalid`'s `didYouMean` shape.
    pub fn invalid_action<S: AsRef<str>>(
        unknown: &str,
        element_id: &str,
        accepted: &[S],
        requested_params: Option<&serde_json::Value>,
        keyboard_entry: bool,
    ) -> Self {
        let names: Vec<&str> = accepted.iter().map(AsRef::as_ref).collect();
        let mut message = if names.is_empty() {
            format!(
                "Unknown action '{}' for element '{}'. This element advertises no actions.",
                unknown, element_id
            )
        } else {
            format!(
                "Unknown action '{}' for element '{}'. This element accepts: {}.",
                unknown,
                element_id,
                names.join(", ")
            )
        };
        let mut context = serde_json::json!({
            "action": unknown,
            "elementId": element_id,
            "supportedActions": names,
        });
        if let Some(suggestion) = super::action_vocabulary::ActionSuggestion::resolve(
            unknown,
            accepted,
            requested_params,
            keyboard_entry,
        ) {
            message.push_str(&suggestion.message_suffix());
            suggestion.attach_to(&mut context);
        }
        Self {
            code: UiBridgeErrorCode::InvalidRequest,
            message,
            recovery: Some(NextAction::new(NextActionKind::FixRequest)),
            context: Some(context),
        }
    }

    /// Reject `{action:"type", params:{value:"..."}}` BEFORE the IPC + Phase 5
    /// `RecoveryExecutor` chain can synthesize a misleading success. Issued
    /// when the caller named `value` (the param for `setValue` / `select`)
    /// instead of `text`. Mirrors the SDK-side `WRONG_TYPE_PARAM` envelope
    /// added in ui-bridge PR #33 (`relay-handlers.ts::executeElementAction`)
    /// for the non-SDK dispatch path that hits the runner directly. Docs
    /// reference: `ui-bridge/docs-site/docs/api/runner-features.md` §
    /// "Per-action param names" promises `HTTP 400` with the literal
    /// `type: 'value' is unknown; did you mean 'text'?` message.
    ///
    /// `context.didYouMean` + `context.field` give callers a deterministic
    /// self-correction hint without a round-trip — the
    /// `recovery: { didYouMean: "text", field: "params.text" }` contract
    /// documented in the loop B iter 2 spec.
    pub fn type_param_invalid() -> Self {
        Self {
            code: UiBridgeErrorCode::InvalidParam,
            message: "type: 'value' is unknown; did you mean 'text'?".to_string(),
            recovery: Some(NextAction::new(NextActionKind::FixRequest)),
            context: Some(serde_json::json!({
                "action": "type",
                "provided": "value",
                "didYouMean": "text",
                "field": "params.text",
            })),
        }
    }

    /// Reject `{action:"type", params:{}}` (no `text`, no `value`) BEFORE
    /// the recovery chain. Sibling of [`type_param_invalid`] for the
    /// missing-field case. Returned as HTTP 400 with `code: MISSING_PARAM`
    /// so the caller can distinguish "field absent" from "field present
    /// with wrong name" without parsing the prose. Docs reference: same
    /// section as `type_param_invalid` — the runner-side analogue of the
    /// SDK's `MISSING_PARAM` envelope (ui-bridge PR #33).
    pub fn type_param_missing() -> Self {
        Self {
            code: UiBridgeErrorCode::MissingParam,
            message: "type requires 'text' parameter".to_string(),
            recovery: Some(NextAction::new(NextActionKind::FixRequest)),
            context: Some(serde_json::json!({
                "action": "type",
                "required": ["text"],
                "field": "params.text",
            })),
        }
    }

    /// Reject `wait-for-element-state` when the `state` parameter is not in
    /// the recognised enum — see `intents::ALLOWED_STATES`, which the caller
    /// passes in as `allowed`. Loop iter-2 item 3 —
    /// previously returned an `api_error(prose)` envelope with no machine-
    /// readable code, making the error indistinguishable from any other
    /// transport failure. Now: HTTP 400 with `error_detail.code:
    /// "INVALID_STATE"` and `context.allowed_states` for self-correction.
    pub fn invalid_state(provided: &str, allowed: &[&str]) -> Self {
        Self {
            code: UiBridgeErrorCode::InvalidState,
            message: format!(
                "wait-for-element-state: unknown state '{}', expected {}",
                provided,
                allowed.join("|")
            ),
            recovery: Some(NextAction::new(NextActionKind::FixRequest)),
            context: Some(serde_json::json!({
                "code": "INVALID_STATE",
                "provided_state": provided,
                "allowed_states": allowed,
            })),
        }
    }

    /// Reject `tab/activate` when the `tabId` parameter is not in the
    /// static `VALID_TAB_IDS` registry. Loop iter-3 item 1 — previously
    /// the handler returned `ApiResponse { error_detail: None, ... }`,
    /// so `error_detail.code` came back as `null` even though the prose
    /// `error` and `data.knownTabs` payload were present. Now: HTTP 400
    /// with `error_detail.code: "INVALID_TAB_ID"` and `context.knownTabs`
    /// for self-correction, matching the rest of the envelope taxonomy.
    pub fn invalid_tab_id(provided: &str, known: &[&str]) -> Self {
        Self {
            code: UiBridgeErrorCode::InvalidTabId,
            message: format!("Unknown tabId: \"{}\"", provided),
            recovery: Some(NextAction::new(NextActionKind::FixRequest)),
            context: Some(serde_json::json!({
                "code": "INVALID_TAB_ID",
                "tabId": provided,
                "knownTabs": known,
            })),
        }
    }

    /// Reject `GET /control/element/:id` when the registry has no entry
    /// for the requested element id. Loop iter-3 item 3 — previously
    /// `wrap_ipc_result` produced `ApiResponse { success:false, error_detail
    /// .code: null, error: "" }` on the empty-error case because the
    /// frontend's `get_element` IPC handler returns `{ success:false,
    /// error: "" }` for unknown ids (no element to report on). Now: HTTP
    /// 400 with `error_detail.code: "ELEMENT_NOT_FOUND"` and
    /// `context.elementId` carrying the rejected id, matching the rest of
    /// the envelope taxonomy and the existing `element_not_found(selector)`
    /// factory.
    pub fn element_not_found_by_id(element_id: &str) -> Self {
        Self {
            code: UiBridgeErrorCode::ElementNotFound,
            message: format!("No element with id {}", element_id),
            recovery: Some(NextAction::new(NextActionKind::Resnapshot)),
            context: Some(serde_json::json!({
                "code": "ELEMENT_NOT_FOUND",
                "elementId": element_id,
            })),
        }
    }

    pub fn element_not_visible(selector: &str, total_found: usize) -> Self {
        Self {
            code: UiBridgeErrorCode::ElementNotVisible,
            message: format!(
                "Found {} element(s) matching '{}' but none are visible",
                total_found, selector
            ),
            recovery: Some(NextAction::new(NextActionKind::ScrollIntoView)),
            context: Some(serde_json::json!({"selector": selector, "total_found": total_found})),
        }
    }

    pub fn action_failed(message: impl Into<String>) -> Self {
        Self {
            code: UiBridgeErrorCode::ActionFailed,
            message: message.into(),
            recovery: Some(NextAction::new(NextActionKind::Resnapshot)),
            context: None,
        }
    }

    pub fn frontend_not_ready(diagnostics: serde_json::Value) -> Self {
        Self {
            code: UiBridgeErrorCode::FrontendNotReady,
            message: "UI Bridge frontend did not become ready".to_string(),
            recovery: Some(NextAction::retry_after_ms(2000)),
            context: Some(diagnostics),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: UiBridgeErrorCode::InternalError,
            message: message.into(),
            recovery: Some(NextAction::new(NextActionKind::ReportDefect)),
            context: None,
        }
    }
}

/// The readiness gate's serialized diagnostics body, recognised STRUCTURALLY:
/// `Some(body)` only when `error_msg` parses as a JSON object whose top-level
/// `error` is exactly `"frontend_not_ready"`.
fn readiness_diagnostics_body(error_msg: &str) -> Option<serde_json::Value> {
    let body: serde_json::Value = serde_json::from_str(error_msg).ok()?;
    (body.get("error").and_then(|v| v.as_str()) == Some("frontend_not_ready")).then_some(body)
}

/// Classify a transport-level error string into a structured error.
/// Used by wrap_ipc_result and batch handler to convert legacy string errors.
/// Checks both transport-level and assertion-level patterns so that frontend
/// error messages like "No element found" get the correct error code.
pub fn classify_transport_error(error_msg: &str) -> UiBridgeError {
    // A handler's OWN typed code wins over every heuristic below, and is
    // checked FIRST for exactly that reason: the substring arms are guesses
    // about prose, and a guess must never displace a classification the
    // handler actually made. (`TERMINAL_NO_MOUNTED_VIEW`'s message contains
    // "not"; a `SEND_KEYS_INVALID` detail could easily contain "timed out".)
    if let Some(typed) = typed_frontend_code(error_msg) {
        return typed;
    }
    // Transport-level errors.
    //
    // The readiness gate (`request::ui_bridge_request_sync_in_window`) fails
    // with the SERIALIZED `gather_readiness_diagnostics` body,
    // `{"error":"frontend_not_ready","diagnostics":{…}}` — it never contains
    // the prose "did not become ready" (only its serialization-failure
    // fallback does), so matching the prose alone classified every real
    // readiness timeout as `INTERNAL_ERROR` (HTTP 500) instead of
    // `FRONTEND_NOT_READY` (503). The match is STRUCTURAL — the message must
    // parse as a JSON object whose top-level `error` is exactly
    // `"frontend_not_ready"` — because this classifier also runs over
    // frontend refusal prose, and `page_evaluate` forwards user-thrown error
    // strings verbatim: a substring test would turn
    // `SyntaxError: "frontend_not_ready" is not valid JSON` into a readiness
    // failure with a retry hint.
    if let Some(diagnostics) = readiness_diagnostics_body(error_msg) {
        UiBridgeError::frontend_not_ready(diagnostics)
    } else if error_msg.contains("did not become ready") {
        UiBridgeError::frontend_not_ready(serde_json::json!({ "raw": error_msg }))
    } else if error_msg.contains("timed out") {
        UiBridgeError::timeout(0)
    } else if error_msg.contains("circuit breaker") {
        UiBridgeError::circuit_breaker_open()
    } else if error_msg.contains("concurrency limit") {
        UiBridgeError::concurrency_limit()
    } else if error_msg.contains("window not found") || error_msg.contains("Window not found") {
        UiBridgeError::window_not_found()
    }
    // Assertion/element-level errors (from frontend IPC responses)
    else if error_msg.contains("No element found") || error_msg.contains("no element found") {
        UiBridgeError::element_not_found(error_msg)
    } else if error_msg.contains("none are visible") {
        UiBridgeError::element_not_visible(error_msg, 0)
    } else if error_msg.contains("Operation failed") || error_msg.contains("action failed") {
        UiBridgeError::action_failed(error_msg)
    } else {
        UiBridgeError::internal(error_msg)
    }
}

/// Classify an assertion failure detail string into an error code.
/// Used by the verification phase to annotate failure context for AI agents.
pub fn classify_assertion_failure(detail: &str) -> UiBridgeErrorCode {
    if detail.contains("No element found") {
        UiBridgeErrorCode::ElementNotFound
    } else if detail.contains("none are visible") {
        UiBridgeErrorCode::ElementNotVisible
    } else if detail.contains("Unknown assertion type") {
        UiBridgeErrorCode::UnknownAssertionType
    } else {
        UiBridgeErrorCode::AssertionFailed
    }
}

/// The next action a caller takes for an error code.
pub fn next_action_for(code: &UiBridgeErrorCode) -> NextAction {
    match code {
        UiBridgeErrorCode::Timeout => NextAction::retry_after_ms(1000),
        UiBridgeErrorCode::CircuitBreakerOpen => NextAction::retry_later(None),
        UiBridgeErrorCode::ConcurrencyLimitReached => NextAction::retry_after_ms(500),
        UiBridgeErrorCode::FrontendUnresponsive => NextAction::retry_later(None),
        UiBridgeErrorCode::FrontendNotReady => NextAction::retry_after_ms(2000),
        // `retry_later` with NO delay: a wedged native loop does not clear on a fixed
        // backoff, and every retry re-enqueues onto the same blocked queue.
        // The loop *can* recover (a long synchronous handler eventually
        // returns), so it is not `NoneTerminal` either — the caller should
        // wait for the wedge to clear, or take the explicit force-close door.
        UiBridgeErrorCode::EventLoopUnresponsive => NextAction::retry_later(None),
        UiBridgeErrorCode::WindowNotFound => NextAction::new(NextActionKind::NoneTerminal),
        UiBridgeErrorCode::ElementNotFound => NextAction::new(NextActionKind::Resnapshot),
        UiBridgeErrorCode::ElementNotVisible => NextAction::new(NextActionKind::ScrollIntoView),
        UiBridgeErrorCode::ElementNotEnabled => NextAction::new(NextActionKind::WaitForEnabled),
        UiBridgeErrorCode::ElementStale => NextAction::new(NextActionKind::Resnapshot),
        UiBridgeErrorCode::NoDomReference => NextAction::new(NextActionKind::Resnapshot),
        UiBridgeErrorCode::ActionTimeout => NextAction::retry_after_ms(1000),
        UiBridgeErrorCode::ActionRejected => NextAction::retry_after_ms(500),
        UiBridgeErrorCode::ActionFailed => NextAction::new(NextActionKind::Resnapshot),
        UiBridgeErrorCode::AssertionFailed => NextAction::new(NextActionKind::BroadenSelector),
        // The request-shape codes. `FixRequest`, not the `UNRECOVERABLE`
        // ("skip or report failure") they carried before the shared
        // vocabulary: each is a payload the CALLER corrects and re-sends —
        // the context names the accepted values (`supportedActions`,
        // `allowed_states`, `knownTabs`, `didYouMean`) — and re-sending it
        // unchanged fails identically.
        UiBridgeErrorCode::UnknownAssertionType => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::InvalidRequest => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::InvalidParam => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::MissingParam => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::InvalidState => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::InvalidTabId => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::ActionNotSupported => NextAction::new(NextActionKind::FixRequest),
        // The four caller-payload codes. `FixRequest`, not `Resnapshot` (which
        // is what `as_action_failure` used to stamp on them) and not
        // `NoneTerminal`: the caller fixes the named parameter and re-sends.
        UiBridgeErrorCode::SendKeysInvalid => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::WriteTextInvalid => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::PasteTextInvalid => NextAction::new(NextActionKind::FixRequest),
        UiBridgeErrorCode::ScrollbackMaxLinesInvalid => NextAction::new(NextActionKind::FixRequest),
        // Not a payload error: the request is well formed and the pane simply
        // has no mounted view. The remedy is to bring it on screen.
        UiBridgeErrorCode::TerminalNoMountedView => NextAction::new(NextActionKind::ScrollIntoView),
        // A dependency answered badly; it may well answer next time.
        UiBridgeErrorCode::UpstreamFetchFailed => NextAction::retry_after_ms(2000),
        // An unclassified failure inside the runner or its frontend is the
        // product's fault, and saying so is the honest next step — not a
        // "nothing you can do" that hides the defect.
        UiBridgeErrorCode::InternalError => NextAction::new(NextActionKind::ReportDefect),
    }
}

/// The frontend's typed codes, as a table — the ONE place the set is written.
///
/// Every entry is a `code` a frontend handler sets on the `Error` it throws,
/// alongside a message that begins `"<CODE>: "`. Both readers below consult
/// this table and nothing else, so the two carriers cannot answer differently,
/// and a code the frontend stops emitting simply stops matching rather than
/// silently reclassifying something else.
///
/// Keeping the set CLOSED is what separates the prefix reader from
/// pattern-matching prose: it recognises exactly these names, in exactly the
/// documented position, and declines everything else to the existing
/// heuristics.
///
/// The strings are the wire spellings. For the runner's own codes they are
/// also exactly what `UiBridgeErrorCode`'s `SCREAMING_SNAKE_CASE`
/// serialization produces, so the code a caller reads back is the code the
/// handler chose, character for character. The `UB-*` rows are ui-bridge's
/// canonical vocabulary (`codes.json`), which the SDK answers as-is; they and
/// `NO_BASELINE` (below) are the rows whose name and serialization differ.
///
/// The three `UB-ELEM-*` rows are the refusals of the SDK's gated click, which
/// dispatched nothing. A covered target reads back as `ACTION_REJECTED`: the
/// request is well formed and the page's state is in the way. The message
/// names what covers it.
///
/// The design rows (`INVALID_REQUEST` .. `UB-ACTION-REJECTED`) are the failure
/// codes ui-bridge's shared design and quality runtime assigns
/// (`designFailureCode` / `qualityFailureCode`), which `useDesignEvents` sends
/// as the response's `code` field. `NO_BASELINE` is the code both SDK
/// transports answer a baseline diff with no saved baseline; it reads back as
/// `INVALID_STATE`, a precondition the caller fixes, not a runner defect.
const TYPED_FRONTEND_CODES: &[(&str, UiBridgeErrorCode)] = &[
    ("SEND_KEYS_INVALID", UiBridgeErrorCode::SendKeysInvalid),
    ("WRITE_TEXT_INVALID", UiBridgeErrorCode::WriteTextInvalid),
    ("PASTE_TEXT_INVALID", UiBridgeErrorCode::PasteTextInvalid),
    (
        "SCROLLBACK_MAX_LINES_INVALID",
        UiBridgeErrorCode::ScrollbackMaxLinesInvalid,
    ),
    (
        "TERMINAL_NO_MOUNTED_VIEW",
        UiBridgeErrorCode::TerminalNoMountedView,
    ),
    (
        "UPSTREAM_FETCH_FAILED",
        UiBridgeErrorCode::UpstreamFetchFailed,
    ),
    ("INVALID_REQUEST", UiBridgeErrorCode::InvalidRequest),
    ("ELEMENT_NOT_FOUND", UiBridgeErrorCode::ElementNotFound),
    ("NO_DOM_REFERENCE", UiBridgeErrorCode::NoDomReference),
    ("UB-ACTION-TIMEOUT", UiBridgeErrorCode::ActionTimeout),
    ("UB-ACTION-REJECTED", UiBridgeErrorCode::ActionRejected),
    ("NO_BASELINE", UiBridgeErrorCode::InvalidState),
    ("UB-ELEM-DISABLED", UiBridgeErrorCode::ElementNotEnabled),
    ("UB-ELEM-NOT-VISIBLE", UiBridgeErrorCode::ElementNotVisible),
    ("UB-ELEM-BLOCKED", UiBridgeErrorCode::ActionRejected),
];

/// Look a handler's code up BY NAME — the STRUCTURED channel.
///
/// UI Bridge SDK 0.24 hoists a thrown error's `.code` onto the action result
/// (`{success:false, error, code}`), explicitly so "the runner's `data.code`
/// read sees the handler's code rather than nothing", and
/// [`super::request::extract_response_data`] flattens that onto the payload
/// `wrap_ipc_result` inspects. Reading a field is strictly better than reading
/// a message, so this is tried first; the prefix parse below stays as the
/// fallback for the paths that have no such field — the generic IPC catch in
/// `useUIBridgeEventHandler`, which forwards only `error.message`, and any
/// older SDK.
pub fn typed_frontend_code_by_name(code_name: &str, message: &str) -> Option<UiBridgeError> {
    TYPED_FRONTEND_CODES
        .iter()
        .find(|(name, _)| *name == code_name)
        .map(|(_, code)| UiBridgeError {
            code: *code,
            message: message.to_string(),
            recovery: Some(next_action_for(code)),
            context: None,
        })
}

/// Recover a handler's own typed code from the `"<CODE>: <detail>"` message
/// contract, or `None` when the message does not carry one.
///
/// The message is preserved VERBATIM — including its prefix. Stripping it
/// would make the wire body depend on whether this table happened to know the
/// code, and the prose is the diagnosis a human reads.
pub fn typed_frontend_code(error_msg: &str) -> Option<UiBridgeError> {
    for (prefix, code) in TYPED_FRONTEND_CODES {
        // `": "` and not just `':'`: `FOO_BAR:` as a bare word is not the
        // contract, and requiring the separator keeps a future code that is a
        // prefix of another from matching by accident.
        if let Some(rest) = error_msg.strip_prefix(prefix) {
            if rest.starts_with(": ") {
                return Some(UiBridgeError {
                    code: *code,
                    message: error_msg.to_string(),
                    recovery: Some(next_action_for(code)),
                    context: None,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod component_action_params_tests {
    //! Lock down that the component-action request accepts BOTH the wrapped
    //! `{"params":{...}}` shape and the bare shape the action's `paramSchema`
    //! advertises (`{"layoutId":"single"}`) — the friction fix for the
    //! undocumented wrapper trap.

    use super::UIBridgeComponentActionRequest;

    fn parse(body: serde_json::Value) -> Option<serde_json::Value> {
        serde_json::from_value::<UIBridgeComponentActionRequest>(body)
            .expect("deserialize")
            .merged_params()
    }

    #[test]
    fn bare_shape_is_accepted_as_params() {
        let out = parse(serde_json::json!({ "layoutId": "single" }));
        assert_eq!(out, Some(serde_json::json!({ "layoutId": "single" })));
    }

    #[test]
    fn wrapped_shape_still_works() {
        let out = parse(serde_json::json!({ "params": { "layoutId": "quad" } }));
        assert_eq!(out, Some(serde_json::json!({ "layoutId": "quad" })));
    }

    #[test]
    fn explicit_params_wins_over_flat_collision() {
        let out = parse(serde_json::json!({
            "params": { "layoutId": "quad" },
            "layoutId": "single"
        }));
        assert_eq!(out, Some(serde_json::json!({ "layoutId": "quad" })));
    }

    #[test]
    fn empty_body_yields_no_params() {
        let out = parse(serde_json::json!({}));
        assert_eq!(out, None);
    }
}

#[cfg(test)]
mod iter3_factory_tests {
    //! Iter-3 — lock down the envelope shape of the new error-code
    //! factories so the wire contracts callers depend on can't drift.
    //! The `UiBridgeError` struct serialises to JSON with camelCase
    //! field names; the `code` is the SCREAMING_SNAKE_CASE wire string;
    //! the `context` carries structured self-correction payload.

    use super::{UiBridgeError, UiBridgeErrorCode};

    /// Iter-3 item 3 — `element_not_found_by_id` produces a
    /// `ELEMENT_NOT_FOUND`-coded detail whose `context.elementId`
    /// echoes the rejected id. Locks down what callers see in
    /// `error_detail.code` and `error_detail.context.elementId`
    /// when `GET /control/element/:id` rejects an unknown id.
    #[test]
    fn element_not_found_by_id_envelope_shape() {
        let detail = UiBridgeError::element_not_found_by_id("does-not-exist");
        assert!(
            matches!(detail.code, UiBridgeErrorCode::ElementNotFound),
            "code must be ElementNotFound"
        );
        assert!(
            detail.message.contains("does-not-exist"),
            "message echoes the rejected element id, got: {}",
            detail.message
        );
        let ctx = detail
            .context
            .as_ref()
            .expect("context must carry the structured payload");
        assert_eq!(
            ctx.get("code").and_then(|v| v.as_str()),
            Some("ELEMENT_NOT_FOUND")
        );
        assert_eq!(
            ctx.get("elementId").and_then(|v| v.as_str()),
            Some("does-not-exist")
        );
    }

    /// Iter-3 item 1 — `invalid_tab_id` factory contract: code is
    /// `INVALID_TAB_ID`, `context.tabId` echoes the rejected id, and
    /// `context.knownTabs` enumerates the full registry. This is the
    /// canonical structured surface; the prose `error` field is for
    /// human-readable debugging.
    #[test]
    fn invalid_tab_id_factory_envelope_shape() {
        let known = &["specs", "fleet", "terminal"];
        let detail = UiBridgeError::invalid_tab_id("not-a-tab", known);
        assert!(
            matches!(detail.code, UiBridgeErrorCode::InvalidTabId),
            "code must be InvalidTabId"
        );
        assert!(
            detail.message.contains("not-a-tab"),
            "message echoes the rejected id"
        );
        let ctx = detail
            .context
            .as_ref()
            .expect("context must carry the structured payload");
        assert_eq!(
            ctx.get("code").and_then(|v| v.as_str()),
            Some("INVALID_TAB_ID")
        );
        let known_arr = ctx
            .get("knownTabs")
            .and_then(|v| v.as_array())
            .expect("context.knownTabs must be an array");
        let names: Vec<&str> = known_arr.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(names, vec!["specs", "fleet", "terminal"]);
    }
}

#[cfg(test)]
mod discovery_options_grammar_tests {
    use super::UIBridgeDiscoveryRequest;

    fn resolved(body: &str) -> (Option<bool>, Option<bool>) {
        let req: UIBridgeDiscoveryRequest =
            serde_json::from_str(body).expect("body should deserialize");
        let o = req.resolve();
        (o.include_hidden, o.interactive_only)
    }

    /// The reported defect: the SDK's own `{"options": {...}}` spelling
    /// deserialized to all-`None` and the handler forwarded nulls, so
    /// `{"options":{"includeHidden":true,"interactiveOnly":false}}` returned
    /// 122 elements where the top-level spelling returned 208. Two grammars
    /// for one concept, one of them silently inert.
    ///
    /// All four spellings must now agree.
    #[test]
    fn all_four_spellings_agree() {
        let expected = (Some(true), Some(false));
        assert_eq!(
            resolved(r#"{"include_hidden":true,"interactive_only":false}"#),
            expected,
            "top-level snake_case"
        );
        assert_eq!(
            resolved(r#"{"includeHidden":true,"interactiveOnly":false}"#),
            expected,
            "top-level camelCase"
        );
        assert_eq!(
            resolved(r#"{"options":{"includeHidden":true,"interactiveOnly":false}}"#),
            expected,
            "nested camelCase — the spelling that was silently ignored"
        );
        assert_eq!(
            resolved(r#"{"options":{"include_hidden":true,"interactive_only":false}}"#),
            expected,
            "nested snake_case"
        );
    }

    /// Existing top-level callers must resolve to exactly what they did
    /// before, so adding `options` support cannot change any live request.
    #[test]
    fn top_level_wins_over_nested_on_conflict() {
        let req: UIBridgeDiscoveryRequest = serde_json::from_str(
            r#"{"includeHidden":true,"options":{"includeHidden":false,"interactiveOnly":false}}"#,
        )
        .unwrap();
        let o = req.resolve();
        assert_eq!(o.include_hidden, Some(true), "top-level must win");
        // ...while a field only the nested form carries is still honoured.
        assert_eq!(o.interactive_only, Some(false));
    }

    #[test]
    fn an_empty_body_resolves_to_no_filters() {
        let req: UIBridgeDiscoveryRequest = serde_json::from_str("{}").unwrap();
        let o = req.resolve();
        assert_eq!(o.include_hidden, None);
        assert_eq!(o.interactive_only, None);
        assert_eq!(o.limit, None);
    }

    /// The non-boolean filters travel through the nested form too — a caller
    /// putting everything in `options` must not be half-honoured.
    #[test]
    fn nested_options_carry_every_filter() {
        let req: UIBridgeDiscoveryRequest = serde_json::from_str(
            r##"{"options":{"root":"#app","limit":5,"selector":".btn","types":["button"],"force":true}}"##,
        )
        .unwrap();
        let o = req.resolve();
        assert_eq!(o.root.as_deref(), Some("#app"));
        assert_eq!(o.limit, Some(5));
        assert_eq!(o.selector.as_deref(), Some(".btn"));
        assert_eq!(o.types, Some(vec!["button".to_string()]));
        assert_eq!(o.force, Some(true));
    }

    fn ipc(body: serde_json::Value) -> (serde_json::Map<String, serde_json::Value>, bool) {
        UIBridgeDiscoveryRequest::discover_ipc_request(&body).expect("body should deserialize")
    }

    /// Plan 2026-09-20-fleet-tab-attach-loses-the-grant-push-race item 8: the
    /// handler narrowed the payload to six keys, so `includeMedia` /
    /// `includeContent` / `text` / `testId` never reached the SDK. Every
    /// `FindRequest` filter must now travel, from either spelling.
    #[test]
    fn untyped_filters_are_forwarded_whole() {
        let (opts, force) = ipc(serde_json::json!({
            "interactive_only": false,
            "includeMedia": true,
            "includeContent": true,
            "options": { "testId": "save", "role": "button" },
        }));
        assert_eq!(opts["includeMedia"], true);
        assert_eq!(opts["includeContent"], true);
        assert_eq!(opts["testId"], "save");
        assert_eq!(opts["role"], "button");
        assert_eq!(
            opts["interactiveOnly"], false,
            "snake_case folds to camelCase"
        );
        assert!(!opts.contains_key("interactive_only"));
        assert!(
            !opts.contains_key("options"),
            "the wrapper must not nest itself"
        );
        assert!(!force);
    }

    /// An unset typed filter is OMITTED, never `null`: the frontend seeds
    /// `includeHidden: true` beneath the caller's filters, and a forwarded
    /// `null` overrode that seed with a value the SDK reads as false.
    #[test]
    fn unset_typed_filters_are_omitted_not_null() {
        let (opts, force) = ipc(serde_json::json!({ "force": true }));
        assert!(opts.is_empty(), "expected no keys, got {opts:?}");
        assert!(force);
        assert!(!opts.contains_key("force"), "force travels beside options");
    }

    /// An explicit `includeHidden: false` still reaches the SDK, so a caller
    /// can opt into the visibility filter.
    #[test]
    fn explicit_include_hidden_false_is_forwarded() {
        let (opts, _) = ipc(serde_json::json!({ "include_hidden": false }));
        assert_eq!(opts["includeHidden"], false);
    }

    /// Precedence for untyped keys matches `resolve`: top-level beats nested.
    #[test]
    fn top_level_untyped_key_wins_over_nested() {
        let (opts, _) = ipc(serde_json::json!({
            "text": "top",
            "options": { "text": "nested", "limit": 3 },
        }));
        assert_eq!(opts["text"], "top");
        assert_eq!(opts["limit"], 3);
    }

    #[test]
    fn a_mistyped_typed_filter_is_rejected() {
        assert!(
            UIBridgeDiscoveryRequest::discover_ipc_request(&serde_json::json!({
                "limit": "five"
            }))
            .is_err()
        );
    }
}

#[cfg(test)]
mod typed_frontend_code_tests {
    //! The typed codes a frontend handler sets must survive dispatch
    //! (manual-test-loop iteration 26, item 3).
    //!
    //! What was measured on `origin/main`: every rejection from the four fixes
    //! iterations 21-25 landed came back as
    //!
    //! ```json
    //! {"code":"ACTION_FAILED",
    //!  "error":"SEND_KEYS_INVALID: 'modifiers' for key 'c' must be …",
    //!  "error_detail":{"code":"ACTION_FAILED","recovery":"RESNAPSHOT"}}
    //! ```
    //!
    //! The handler's `err.code` survived only as a message PREFIX, because
    //! `classify_transport_error` fell through to `InternalError` and
    //! `as_action_failure` re-coded that to `ActionFailed`. A caller branching
    //! on `code` could not tell "your payload was malformed" from "the terminal
    //! died" without string-matching prose — the exact thing a machine-readable
    //! code exists to prevent. `RESNAPSHOT` was wrong advice on top of that: no
    //! amount of re-snapshotting fixes `maxLines: "abc"`.

    use super::{classify_transport_error, UiBridgeErrorCode};
    use qontinui_types::refusal::{NextAction, NextActionKind};

    fn code_of(msg: &str) -> String {
        serde_json::to_value(classify_transport_error(msg).code)
            .expect("serialize")
            .as_str()
            .expect("string")
            .to_string()
    }

    #[test]
    fn each_typed_terminal_code_survives_classification() {
        for code in [
            "SEND_KEYS_INVALID",
            "WRITE_TEXT_INVALID",
            "PASTE_TEXT_INVALID",
            "SCROLLBACK_MAX_LINES_INVALID",
            "TERMINAL_NO_MOUNTED_VIEW",
            "UPSTREAM_FETCH_FAILED",
        ] {
            let msg = format!("{code}: something the caller sent is wrong");
            assert_eq!(code_of(&msg), code, "classifying {msg:?}");
        }
    }

    #[test]
    fn the_measured_send_keys_message_is_no_longer_internal_error() {
        // Verbatim from the live reproduction.
        let msg = "SEND_KEYS_INVALID: 'modifiers' for key 'c' must be an object of \
                   boolean flags; received a string";
        assert_eq!(code_of(msg), "SEND_KEYS_INVALID");
        assert!(!matches!(
            classify_transport_error(msg).code,
            UiBridgeErrorCode::InternalError | UiBridgeErrorCode::ActionFailed
        ));
    }

    #[test]
    fn a_caller_payload_error_recovers_by_fixing_the_request_not_resnapshotting() {
        let detail = classify_transport_error("SCROLLBACK_MAX_LINES_INVALID: 'maxLines' must be …");
        assert_eq!(
            detail.recovery,
            Some(NextAction::new(NextActionKind::FixRequest))
        );
        let wire = serde_json::to_value(&detail).expect("serialize");
        assert_eq!(wire["recovery"], serde_json::json!({"kind": "fix_request"}));
    }

    #[test]
    fn a_missing_mounted_view_is_not_a_payload_error() {
        // The request is well formed; the remedy is to bring the pane on
        // screen. `FIX_REQUEST` would send the caller to edit a correct payload.
        let detail = classify_transport_error(
            "TERMINAL_NO_MOUNTED_VIEW: 'focus' needs a mounted terminal view …",
        );
        assert_eq!(
            detail.recovery,
            Some(NextAction::new(NextActionKind::ScrollIntoView))
        );
    }

    #[test]
    fn the_message_is_preserved_verbatim_including_its_prefix() {
        let msg = "WRITE_TEXT_INVALID: 'text' must be a string; received a number";
        assert_eq!(classify_transport_error(msg).message, msg);
    }

    #[test]
    fn the_typed_prefix_beats_the_prose_heuristics() {
        // Ordering is load-bearing: a substring arm must never displace a
        // classification the handler actually made.
        assert_eq!(
            code_of("SEND_KEYS_INVALID: the request timed out waiting for nothing"),
            "SEND_KEYS_INVALID"
        );
        assert_eq!(
            code_of("TERMINAL_NO_MOUNTED_VIEW: No element found is a phrase in this prose"),
            "TERMINAL_NO_MOUNTED_VIEW"
        );
    }

    #[test]
    fn a_bare_code_word_is_not_the_contract() {
        // The contract is `"<CODE>: <detail>"`. A message that merely mentions
        // a code, or names one with no detail, is not a typed rejection.
        assert_eq!(
            code_of("the frontend said SEND_KEYS_INVALID somewhere in here"),
            "INTERNAL_ERROR"
        );
        assert_eq!(code_of("SEND_KEYS_INVALID"), "INTERNAL_ERROR");
        assert_eq!(code_of("SEND_KEYS_INVALID:no space"), "INTERNAL_ERROR");
    }

    #[test]
    fn unrecognised_messages_still_classify_exactly_as_before() {
        // The new arm must ADD reach, never move an existing answer.
        assert_eq!(code_of("some unclassifiable failure"), "INTERNAL_ERROR");
        assert_eq!(
            code_of("No element found matching #foo"),
            "ELEMENT_NOT_FOUND"
        );
        assert_eq!(code_of("the request timed out"), "TIMEOUT");
        assert_eq!(code_of("circuit breaker is open"), "CIRCUIT_BREAKER_OPEN");
    }
}

#[cfg(test)]
mod design_runtime_code_tests {
    //! The failure codes ui-bridge's shared design / quality runtime assigns
    //! (`designFailureCode` / `qualityFailureCode`) reach the HTTP response as
    //! typed codes, at the status their row picks. `useDesignEvents` answers a
    //! refused request `{success:false, error, code}`; before these rows,
    //! `wrap_ipc_result` declined every one of them to the prose classifier,
    //! so `INVALID_REQUEST` on `/design/responsive` read back `INTERNAL_ERROR`
    //! (plan `2026-11-15-runner-design-events-adopt-the-shared-ui-bridge-request-runtime`,
    //! Phase 2).

    use crate::mcp::ui_bridge::request::wrap_ipc_result;
    use axum::http::StatusCode;
    use qontinui_types::refusal::{NextAction, NextActionKind};
    use serde_json::json;

    /// `(status, code, recovery)` the runner answers for a frontend envelope
    /// carrying `code`, with a message that does NOT name the code — so the
    /// structured field, not the `"<CODE>: "` prefix reader, decides.
    fn answer(code: &str) -> (StatusCode, String, Option<NextAction>) {
        let envelope = json!({
            "success": false,
            "error": "the shared design runtime refused this request",
            "code": code,
        });
        let (status, body) = wrap_ipc_result(Ok(envelope)).expect_err("a refusal is never a 200");
        let detail = body
            .0
            .error_detail
            .clone()
            .expect("a typed failure carries error_detail");
        let wire = serde_json::to_value(detail.code).expect("serialize");
        (
            status,
            wire.as_str().expect("string").to_string(),
            detail.recovery,
        )
    }

    #[test]
    fn invalid_request_is_a_400_fix_the_request() {
        let (status, code, recovery) = answer("INVALID_REQUEST");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "INVALID_REQUEST");
        assert_eq!(recovery, Some(NextAction::new(NextActionKind::FixRequest)));
    }

    #[test]
    fn element_not_found_is_a_400_resnapshot() {
        let (status, code, recovery) = answer("ELEMENT_NOT_FOUND");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "ELEMENT_NOT_FOUND");
        assert_eq!(recovery, Some(NextAction::new(NextActionKind::Resnapshot)));
    }

    #[test]
    fn no_dom_reference_is_a_400_resnapshot() {
        let (status, code, recovery) = answer("NO_DOM_REFERENCE");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "NO_DOM_REFERENCE");
        assert_eq!(recovery, Some(NextAction::new(NextActionKind::Resnapshot)));
    }

    #[test]
    fn ub_action_timeout_is_a_retryable_503() {
        let (status, code, recovery) = answer("UB-ACTION-TIMEOUT");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(code, "ACTION_TIMEOUT");
        assert_eq!(recovery, Some(NextAction::retry_after_ms(1000)));
    }

    #[test]
    fn ub_action_rejected_is_a_409() {
        let (status, code, recovery) = answer("UB-ACTION-REJECTED");
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code, "ACTION_REJECTED");
        assert_eq!(recovery, Some(NextAction::retry_after_ms(500)));
    }

    #[test]
    fn a_refused_click_says_what_the_caller_can_do() {
        for (sent, status, code, next) in [
            (
                "UB-ELEM-DISABLED",
                StatusCode::BAD_REQUEST,
                "ELEMENT_NOT_ENABLED",
                NextAction::new(NextActionKind::WaitForEnabled),
            ),
            (
                "UB-ELEM-NOT-VISIBLE",
                StatusCode::BAD_REQUEST,
                "ELEMENT_NOT_VISIBLE",
                NextAction::new(NextActionKind::ScrollIntoView),
            ),
            (
                "UB-ELEM-BLOCKED",
                StatusCode::CONFLICT,
                "ACTION_REJECTED",
                NextAction::retry_after_ms(500),
            ),
        ] {
            assert_eq!(
                answer(sent),
                (status, code.to_string(), Some(next)),
                "{sent}"
            );
        }
    }

    #[test]
    fn no_baseline_is_a_400_fix_the_request() {
        let (status, code, recovery) = answer("NO_BASELINE");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "INVALID_STATE");
        assert_eq!(recovery, Some(NextAction::new(NextActionKind::FixRequest)));
    }

    #[test]
    fn a_route_code_outside_the_table_still_falls_to_the_classifier() {
        // `designFailureCode` answers a non-request error with the route's own
        // code; those are deliberately not typed, and keep their 400.
        let (status, code, _) = answer("DESIGN_SNAPSHOT_ERROR");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "INTERNAL_ERROR");
    }
}

#[cfg(test)]
mod readiness_classification_tests {
    use super::*;

    /// The real readiness-gate failure: the serialized diagnostics body.
    #[test]
    fn serialized_readiness_diagnostics_classify_as_frontend_not_ready() {
        let body = serde_json::json!({
            "error": "frontend_not_ready",
            "diagnostics": { "sdk_connected": false, "hint": "x" }
        });
        let err = classify_transport_error(&serde_json::to_string(&body).unwrap());
        assert!(matches!(err.code, UiBridgeErrorCode::FrontendNotReady));
        assert_eq!(err.context, Some(body));
    }

    /// The serialization-failure fallback prose still classifies.
    #[test]
    fn readiness_fallback_prose_still_classifies() {
        let err = classify_transport_error(
            "UI Bridge: Frontend did not become ready within 10s (diagnostics serialization failed)",
        );
        assert!(matches!(err.code, UiBridgeErrorCode::FrontendNotReady));
    }

    /// Negative control: a user-thrown error that merely MENTIONS the token
    /// (page_evaluate forwards these verbatim) is not a readiness failure.
    #[test]
    fn prose_mentioning_the_token_is_not_frontend_not_ready() {
        for msg in [
            r#"SyntaxError: "frontend_not_ready" is not valid JSON"#,
            r#"{"error":"something_else","note":"frontend_not_ready"}"#,
            r#"["frontend_not_ready"]"#,
        ] {
            let err = classify_transport_error(msg);
            assert!(
                !matches!(err.code, UiBridgeErrorCode::FrontendNotReady),
                "{msg} must not classify as FRONTEND_NOT_READY"
            );
        }
    }
}

#[cfg(test)]
mod allowed_actions_tests {
    use super::*;

    /// The shape-error `allowedActions` list is derived from the route's own
    /// allowlist, so it cannot drift from what `is_builtin_action` accepts.
    #[test]
    fn action_request_allowed_actions_equal_supported_action_names() {
        let data = UIBridgeActionRequest::shape_error_data().expect("data");
        assert_eq!(
            data["allowedActions"],
            serde_json::json!(crate::mcp::ui_bridge::elements::SUPPORTED_ACTION_NAMES)
        );
    }
}
