//! Node resolution and affordance extraction — the PURE half of the journey
//! producer.
//!
//! Everything here is a function of a snapshot (plus, for the modelled case,
//! a spec-check result the caller already computed), so node identity is a
//! deterministic predicate rather than a judgment (plan D1). The async half —
//! looking the spec up and evaluating it — lives in [`super::capture`] and only
//! ever runs on the journey worker task, never on a request path (Phase 0
//! decision 1).
//!
//! ## Privacy
//!
//! Nothing a row can carry is read from user input:
//! - `pageLabel` comes from [`resolve_declared_page_label`] (tabId → activeTab →
//!   slugged `pageContext.name`), or on a `SemanticSnapshot` from the slugged
//!   `page.pageName` — never from `page.pathname`, raw or slugged. A NAME that
//!   mirrors the pathname (`usePageContext({ name: pathname })`) is refused too
//!   ([`name_mirrors_pathname`], a defence-in-depth tripwire);
//! - `pathnameTemplate` is only ever a route PATTERN the app ASSERTS came from
//!   its router: `page.route.pattern` is kept only when `page.route` also
//!   carries `patternSource: "router"`, and is never derived. A string cannot
//!   prove it is a pattern (`/login` and `/search/<secret>` look alike), so an
//!   unasserted pattern is dropped to `null` — FAIL CLOSED — and counted as
//!   `templateUntrusted` in `/journey/health`. The SemanticSnapshot's
//!   `page.routePattern` is not read at all: no SDK producer ever asserts it.
//!   Plan `2026-10-09-journey-ledger-stores-a-concrete-url-path-as-a-route-pattern`
//!   D1;
//! - an affordance is a structural fingerprint (a hash), an ARIA role and a
//!   declared effect — never an element's label, text or value.
//!
//! `spec_id` IS looked up through the full [`resolve_page_label`] (pathname arm
//! included) because that is how a real-URL app's page is matched to its spec,
//! but it is only STORED when a spec with that id exists — so a stored
//! `spec_id` always names an app-authored spec document, never a slugged path.

use std::collections::{BTreeMap, HashMap};

use qontinui_types::ir::IrEffect;
use qontinui_types::journey::JourneyNode;
use qontinui_types::spec_check::{ClassificationStatus, SpecCheckResult};

use crate::spec_api::slug::pathname_to_spec_id;
use crate::state_discovery::capture::{
    name_mirrors_pathname, raw_pathname, resolve_declared_page_label, resolve_page_label,
};
use crate::state_discovery::fingerprint::{extract_role, stable_element_fingerprint};

/// The classification a state must carry to count as PRESENT in a node.
///
/// `Green` is the evaluator's matched class: its match rate is at or above the
/// app's yellow threshold (`ThresholdConfig::classify_match_rate`). `Yellow` is
/// the ambiguous band the helper spot-check exists to resolve, and `Red` is a
/// failed match — counting either would put states into a node that the
/// evaluator itself does not call matched.
pub(crate) const PRESENT_CLASSIFICATION: ClassificationStatus = ClassificationStatus::Green;

/// The page identity a snapshot declares, split into what each consumer may
/// use. See the module doc for why `spec_lookup_label` and `page_label` differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageIdentity {
    /// The id a page spec would be filed under — may be a slugged pathname.
    /// Used ONLY to look a spec up; never stored unless the spec exists.
    pub spec_lookup_label: Option<String>,
    /// The app-declared page label that may be stored in a node.
    pub page_label: Option<String>,
    /// The framework route pattern, when the snapshot carries one AND the
    /// app asserted it came from its router (D1). Never derived.
    pub pathname_template: Option<String>,
    /// The snapshot carried a route pattern WITHOUT the router assertion, so
    /// it was dropped. The caller counts it into `/journey/health`.
    pub template_untrusted: bool,
}

/// The only `page.route.patternSource` value under which a route pattern is
/// stored (D1). Anything else — absent, misspelt, another source — is
/// untrusted.
pub(crate) const ROUTER_PATTERN_SOURCE: &str = "router";

fn non_blank(v: Option<&serde_json::Value>) -> Option<&str> {
    v.and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty())
}

/// Read a snapshot's page identity.
///
/// Two snapshot shapes reach the producer: the UI Bridge CONTROL snapshot
/// (`/control/snapshot` — `page.pageContext`, `page.route`, `activeTab`) and
/// the SDK's `SemanticSnapshot` (the `beforeSnapshot` / `afterSnapshot` of an
/// execute-with-diff — `page.pageName`). Both spellings of the page label are
/// read. The route TEMPLATE is read only from `page.route`, and only when the
/// app asserts `patternSource: "router"` (D1): the SemanticSnapshot's partial
/// route pattern has no producer that asserts it, so it is never read.
pub(crate) fn page_identity(snapshot: &serde_json::Value) -> PageIdentity {
    let page = snapshot.get("page");
    let semantic_page_name = non_blank(page.and_then(|p| p.get("pageName")))
        .filter(|name| !name_mirrors_pathname(snapshot, name))
        .map(pathname_to_spec_id);

    let page_label = resolve_declared_page_label(snapshot).or(semantic_page_name);
    let spec_lookup_label = page_label.clone().or_else(|| resolve_page_label(snapshot));

    let route = page.and_then(|p| p.get("route"));
    let pattern = non_blank(route.and_then(|r| r.get("pattern")));
    let router_asserted = route
        .and_then(|r| r.get("patternSource"))
        .and_then(|v| v.as_str())
        == Some(ROUTER_PATTERN_SOURCE);
    let (pathname_template, template_untrusted) = match pattern {
        Some(p) if router_asserted => (Some(p.trim().to_string()), false),
        Some(_) => (None, true),
        None => (None, false),
    };

    PageIdentity {
        spec_lookup_label,
        page_label,
        pathname_template,
        template_untrusted,
    }
}

/// Does the RAW snapshot show a login page? The explorer's auth wall needs
/// this because a node no longer carries a path its app did not assert (D1).
/// The raw path, pattern and names are read here and only the answer leaves:
/// they can hold user input, so they are never stored or logged.
pub(crate) fn raw_page_is_login(snapshot: &serde_json::Value) -> bool {
    use super::explorer::{LOGIN_LABELS, LOGIN_TEMPLATES};
    let Some(page) = snapshot.get("page") else {
        return false;
    };
    let route = page.get("route");
    let pathname = raw_pathname(snapshot);
    let path_is_login = [
        page.get("routePattern"),
        route.and_then(|r| r.get("pattern")),
    ]
    .into_iter()
    .filter_map(non_blank)
    .chain(pathname.as_deref())
    .any(|p| {
        let p = p.trim().trim_end_matches('/').to_ascii_lowercase();
        LOGIN_TEMPLATES.contains(&p.as_str())
    });
    let name_is_login = [
        page.get("pageContext").and_then(|c| c.get("name")),
        page.get("pageName"),
    ]
    .into_iter()
    .filter_map(non_blank)
    .any(|n| LOGIN_LABELS.contains(&pathname_to_spec_id(n).as_str()));
    path_is_login || name_is_login
}

/// What the spec lookup found for a snapshot's page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SpecLookup {
    /// No spec exists for this page (or the app is not registered), or the
    /// lookup itself failed — in which case the failure was logged and the
    /// node is recorded without a spec rather than dropped.
    NoSpec,
    /// A spec exists and was evaluated against the snapshot; these are the
    /// ids of its states classified [`PRESENT_CLASSIFICATION`].
    Evaluated {
        spec_id: String,
        present_state_ids: Vec<String>,
    },
    /// A spec exists but could not be evaluated against this snapshot (e.g.
    /// the snapshot is a `SemanticSnapshot`, which the evaluator cannot read).
    NotEvaluable { spec_id: String },
}

/// The states of an evaluation that count as present in the node.
pub(crate) fn present_state_ids(result: &SpecCheckResult) -> Vec<String> {
    present_among(&result.state_results)
}

fn present_among(states: &[qontinui_types::spec_check::StateMatchResult]) -> Vec<String> {
    states
        .iter()
        .filter(|s| s.classification == PRESENT_CLASSIFICATION)
        .map(|s| s.state_id.clone())
        .collect()
}

/// Build the node for a snapshot from its identity and the spec lookup.
///
/// - `Evaluated` with at least one present state → MODELLED node
///   `(spec_id, those state ids)`;
/// - `Evaluated` with none present, or `NotEvaluable` → UNMODELLED node that
///   still carries the `spec_id` (a spec exists for the page; no state of it
///   was matched);
/// - `NoSpec` → UNMODELLED node with no `spec_id`.
///
/// An unmodelled node's key is `unmodelled:<template ?? label ?? unknown>`.
pub(crate) fn build_node(identity: &PageIdentity, lookup: &SpecLookup) -> JourneyNode {
    let (spec_id, state_ids): (Option<String>, Vec<String>) = match lookup {
        SpecLookup::NoSpec => (None, Vec::new()),
        SpecLookup::NotEvaluable { spec_id } => (Some(spec_id.clone()), Vec::new()),
        SpecLookup::Evaluated {
            spec_id,
            present_state_ids,
        } => (Some(spec_id.clone()), present_state_ids.clone()),
    };
    JourneyNode::new(
        spec_id,
        state_ids,
        identity.pathname_template.clone(),
        identity.page_label.clone(),
    )
}

/// What a snapshot shows of WHICH page it is: its identity and the digest of
/// its interactive affordances. Two equal marks are the same page as far as
/// the ledger can tell, before the spec lookup a node needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageMark {
    identity: PageIdentity,
    digest: String,
}

/// The [`PageMark`] of a snapshot (its [`super::capture::snapshot_view`]).
pub(crate) fn page_mark(snapshot: &serde_json::Value) -> PageMark {
    PageMark {
        identity: page_identity(snapshot),
        digest: affordance_digest(&extract_affordances(snapshot)),
    }
}

/// The node used as `from_node` when an action arrives before this runner
/// has resolved ANY node for the app: unmodelled, nothing known.
pub(crate) fn unknown_node() -> JourneyNode {
    JourneyNode::new(None, Vec::<String>::new(), None, None)
}

// ---------------------------------------------------------------------------
// Affordances
// ---------------------------------------------------------------------------

/// Severity order of a declared effect: `read < write < destructive`.
fn severity(effect: IrEffect) -> u8 {
    match effect {
        IrEffect::Read => 0,
        IrEffect::Write => 1,
        IrEffect::Destructive => 2,
    }
}

fn parse_effect(v: Option<&serde_json::Value>) -> Option<IrEffect> {
    v.and_then(|v| serde_json::from_value::<IrEffect>(v.clone()).ok())
}

/// One interactive affordance seen in a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Affordance {
    /// Structural fingerprint — [`stable_element_fingerprint`] for an element,
    /// [`component_action_fingerprint`] for a component action.
    pub fingerprint: String,
    pub role: Option<String>,
    /// The affordance's declared effect, fail-closed (see
    /// [`element_declared_effect`]).
    pub declared_effect: Option<IrEffect>,
    /// Plan D4 rule 3's explicit navigation arm: `role` ∈ {link, menuitem,
    /// tab} or `type` ∈ {link, menuitem}. Nothing else counts (not
    /// `semanticType`, not a parent context — see D4 "Resolved").
    pub navigation: bool,
}

/// D4 rule 3: an explicit navigation role or type.
pub(crate) fn is_navigation_affordance(role: Option<&str>, element_type: Option<&str>) -> bool {
    let norm = |s: &str| s.trim().to_ascii_lowercase();
    role.map(norm)
        .is_some_and(|r| matches!(r.as_str(), "link" | "menuitem" | "tab"))
        || element_type
            .map(norm)
            .is_some_and(|t| matches!(t.as_str(), "link" | "menuitem"))
}

/// Digest of a snapshot's interactive ELEMENT affordances: the sorted,
/// deduped set of their fingerprints, hashed. Two snapshots with equal node
/// keys but different digests exposed different affordances, so an edge
/// between them is `changed`, never `no_change`.
pub(crate) fn affordance_digest(index: &AffordanceIndex) -> String {
    use sha2::{Digest, Sha256};
    let fingerprints: std::collections::BTreeSet<&str> = index
        .elements
        .values()
        .map(|e| e.affordance.fingerprint.as_str())
        .collect();
    let mut hasher = Sha256::new();
    for fp in fingerprints {
        hasher.update(fp.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An element's affordance plus its per-action declared effects, kept so a
/// trigger can name the effect of the ONE action it fired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ElementAffordance {
    pub affordance: Affordance,
    /// `customActions[].id` → its declared effect (absent = undeclared).
    pub action_effects: BTreeMap<String, Option<IrEffect>>,
    /// The element lists the standard `click` among its `actions`. Read off
    /// the same snapshot layer as everything above, so a check of it can
    /// never look at a different layer of the answer than the index did.
    pub offers_click: bool,
    /// Role or type `menuitem`. D4's navigation arm admits it, but a menu item
    /// is as often a command ("Delete", "Log out") as a link, so the explorer
    /// fires one only on a declared `read` (`explorer::live_activation`).
    pub menu_item: bool,
}

/// Every affordance a snapshot exposes, indexed the way triggers name them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AffordanceIndex {
    /// Element id → affordance.
    pub elements: HashMap<String, ElementAffordance>,
    /// `(component id, action id)` → affordance.
    pub component_actions: HashMap<(String, String), Affordance>,
}

impl AffordanceIndex {
    /// Distinct affordances by fingerprint, deterministic order. Two elements
    /// that fingerprint identically are ONE affordance (the frontier key is
    /// the fingerprint), so a duplicate never reaches the batched upsert,
    /// where it would make `ON CONFLICT DO UPDATE` touch a row twice.
    pub fn distinct(&self) -> Vec<Affordance> {
        let mut by_fp: BTreeMap<String, Affordance> = BTreeMap::new();
        let all = self
            .elements
            .values()
            .map(|e| &e.affordance)
            .chain(self.component_actions.values());
        for a in all {
            by_fp
                .entry(a.fingerprint.clone())
                .and_modify(|existing| {
                    // Keep the MOST severe declaration and the first role seen:
                    // the merge must not launder a destructive affordance into
                    // a read one.
                    existing.declared_effect =
                        merge_effect(existing.declared_effect, a.declared_effect);
                    if existing.role.is_none() {
                        existing.role = a.role.clone();
                    }
                })
                .or_insert_with(|| a.clone());
        }
        by_fp.into_values().collect()
    }
}

fn merge_effect(a: Option<IrEffect>, b: Option<IrEffect>) -> Option<IrEffect> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if severity(x) >= severity(y) { x } else { y }),
        (Some(x), None) | (None, Some(x)) => {
            // One side undeclared: a known write/destructive still dominates,
            // but a lone `read` cannot vouch for an undeclared sibling.
            (severity(x) > 0).then_some(x)
        }
        (None, None) => None,
    }
}

/// The fingerprint of a component action: `component:<componentId>:<actionId>`.
/// Shared by the frontier (what was seen) and the component-action trigger
/// (what was fired), which is what lets an edge clear its frontier row.
pub(crate) fn component_action_fingerprint(component_id: &str, action_id: &str) -> String {
    format!("component:{component_id}:{action_id}")
}

/// An element's declared effect, FAIL-CLOSED.
///
/// Standard actions (`actions: ["click", …]`) carry no declaration; custom
/// actions (`customActions: [{id, effect}]`) may. The element's effect is the
/// most severe DECLARED effect among its custom actions, except that a `read`
/// is only trusted when every action the element exposes is a custom action
/// declared `read` — otherwise an undeclared `click` would inherit "safe" from
/// a neighbour. A declared `write` / `destructive` always stands: knowing that
/// one action is dangerous is enough to never treat the element as safe.
pub(crate) fn element_declared_effect(element: &serde_json::Value) -> Option<IrEffect> {
    let custom: Vec<(Option<&str>, Option<IrEffect>)> = element
        .get("customActions")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .map(|a| {
                    (
                        a.get("id").and_then(|v| v.as_str()),
                        parse_effect(a.get("effect")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    // The runner folds each custom action's id INTO `actions`
    // (`advertise_custom_actions_in_payload`), so a name in `actions` that is
    // also a custom action id is not a standard (undeclared) action (n1).
    let standard = element
        .get("actions")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str())
        .any(|name| !custom.iter().any(|(id, _)| *id == Some(name)));

    let max = custom
        .iter()
        .filter_map(|(_, e)| *e)
        .max_by_key(|e| severity(*e));
    match max {
        Some(e) if severity(e) > 0 => Some(e),
        Some(e) if !standard && custom.iter().all(|(_, eff)| eff.is_some()) => Some(e),
        _ => None,
    }
}

/// An element is an affordance when it declares a custom action, or advertises
/// built-in actions and is not a content or media row.
///
/// The classification arm is load-bearing since `@qontinui/ui-bridge` 0.46:
/// every kind advertises the every-element verbs, a media row included (a
/// canvas takes `sendKeys`), so a non-empty `actions` no longer separates an
/// image from a button — and counting every `<img>` would put it in the digest
/// and the frontier as an unexplored control. See
/// [`crate::mcp::ui_bridge::element_kind::is_content_or_media_row`].
fn element_is_interactive(element: &serde_json::Value) -> bool {
    let non_empty = |key: &str| {
        element
            .get(key)
            .and_then(|a| a.as_array())
            .is_some_and(|a| !a.is_empty())
    };
    non_empty("customActions")
        || (non_empty("actions")
            && !crate::mcp::ui_bridge::element_kind::is_content_or_media_row(element))
}

/// True for an element whose text is USER INPUT rather than an app-declared
/// label: `input` / `textarea` / `textbox` (by `type` or `tagName`), a
/// contenteditable element, or a `combobox` / `searchbox` / `textbox` role.
///
/// `textbox` is in the `type` arm because `@qontinui/ui-bridge` 0.46 kinds an
/// ARIA textbox and a role-less contenteditable `textbox` (the 0.38 registry
/// said `input` for the first and `custom` for the second, its auto-register
/// hook `generic`) — and a contenteditable `<div>` carries no implicit ARIA
/// role, so without it the row would fall through every arm and fold what the
/// user typed into its fingerprint.
pub(crate) fn is_input_like(element: &serde_json::Value) -> bool {
    let lower = |key: &str| {
        element
            .get(key)
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
    };
    let kind = |k: Option<String>| {
        k.is_some_and(|t| matches!(t.as_str(), "input" | "textarea" | "textbox"))
    };
    let editable = ["contenteditable", "contentEditable", "isContentEditable"]
        .iter()
        .any(|k| {
            element
                .get(*k)
                .or_else(|| element.get("attributes").and_then(|a| a.get(*k)))
                .is_some_and(|v| v == &serde_json::Value::Bool(true) || v.as_str() == Some("true"))
        });
    let role = extract_role(element).map(|r| r.to_ascii_lowercase());
    kind(lower("type"))
        || kind(lower("tagName"))
        || editable
        || role.is_some_and(|r| matches!(r.as_str(), "combobox" | "searchbox" | "textbox"))
}

/// The JOURNEY fingerprint of an element (m5): the co-occurrence
/// [`stable_element_fingerprint`], except that an input-like element's text
/// and value are left out — they are what the user typed, so a fingerprint
/// folding them in would both leak a hash of user input into
/// `targetFingerprint` / `affordance_fingerprint` and split one field into a
/// new affordance per keystroke. The co-occurrence fingerprint itself is
/// unchanged.
pub(crate) fn journey_element_fingerprint(element: &serde_json::Value) -> String {
    if !is_input_like(element) {
        return stable_element_fingerprint(element);
    }
    let mut redacted = element.clone();
    if let Some(obj) = redacted.as_object_mut() {
        for key in ["text", "text_content", "textContent", "value", "innerText"] {
            obj.remove(key);
        }
        if let Some(state) = obj.get_mut("state").and_then(|s| s.as_object_mut()) {
            state.remove("value");
            state.remove("textContent");
        }
    }
    stable_element_fingerprint(&redacted)
}

/// Index every interactive affordance of a snapshot: each element with at
/// least one action (standard or custom), and each component action.
pub(crate) fn extract_affordances(snapshot: &serde_json::Value) -> AffordanceIndex {
    let mut index = AffordanceIndex::default();

    for element in snapshot
        .get("elements")
        .and_then(|e| e.as_array())
        .into_iter()
        .flatten()
    {
        let Some(id) = element.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if !element_is_interactive(element) {
            continue;
        }
        let action_effects = element
            .get("customActions")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
            .filter_map(|a| {
                let id = a.get("id").and_then(|v| v.as_str())?;
                Some((id.to_string(), parse_effect(a.get("effect"))))
            })
            .collect();
        let offers_click = element
            .get("actions")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
            .any(|a| a.as_str() == Some("click"));
        let menu_item = [
            extract_role(element).as_deref(),
            element
                .get("type")
                .or_else(|| element.get("tagName"))
                .and_then(|v| v.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|s| s.trim().eq_ignore_ascii_case("menuitem"));
        index.elements.insert(
            id.to_string(),
            ElementAffordance {
                affordance: Affordance {
                    fingerprint: journey_element_fingerprint(element),
                    navigation: is_navigation_affordance(
                        extract_role(element).as_deref(),
                        element
                            .get("type")
                            .or_else(|| element.get("tagName"))
                            .and_then(|v| v.as_str()),
                    ),
                    role: extract_role(element),
                    declared_effect: element_declared_effect(element),
                },
                action_effects,
                offers_click,
                menu_item,
            },
        );
    }

    for component in snapshot
        .get("components")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
    {
        let Some(component_id) = component.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        for action in component
            .get("actions")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
        {
            let Some(action_id) = action.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            index.component_actions.insert(
                (component_id.to_string(), action_id.to_string()),
                Affordance {
                    fingerprint: component_action_fingerprint(component_id, action_id),
                    role: None,
                    declared_effect: parse_effect(action.get("effect")),
                    navigation: false,
                },
            );
        }
    }

    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use qontinui_types::spec_check::StateMatchResult;
    use serde_json::json;

    fn state(id: &str, classification: ClassificationStatus) -> StateMatchResult {
        StateMatchResult {
            state_id: id.to_string(),
            state_name: id.to_string(),
            match_rate: 1.0,
            classification,
            assertions: Vec::new(),
        }
    }

    fn identity(label: Option<&str>, template: Option<&str>) -> PageIdentity {
        PageIdentity {
            spec_lookup_label: label.map(String::from),
            page_label: label.map(String::from),
            pathname_template: template.map(String::from),
            template_untrusted: false,
        }
    }

    #[test]
    fn the_raw_page_answers_login_without_becoming_identity() {
        for page in [
            json!({ "pathname": "/login" }),
            json!({ "pathname": "/Auth/Signin/" }),
            json!({ "url": "https://app.test/login?next=/x" }),
            json!({ "pathname": "/x", "route": { "pattern": "/login" } }),
            json!({ "pathname": "/x", "routePattern": "/signin" }),
            json!({ "pathname": "/x", "pageContext": { "name": "Sign In" } }),
            json!({ "pathname": "/x", "pageName": "Login" }),
        ] {
            assert!(raw_page_is_login(&json!({ "page": page })), "{page}");
        }
        for snapshot in [
            json!({ "page": { "pathname": "/login/help" } }),
            json!({ "page": { "pathname": "/search/login" } }),
            json!({ "page": { "url": "https://login.test/x?to=/login" } }),
            json!({ "page": { "pageContext": { "name": "Login settings" } } }),
            json!({}),
        ] {
            assert!(!raw_page_is_login(&snapshot), "{snapshot}");
        }
        // The answer is a bool: the path itself reaches no identity field.
        let id = page_identity(&json!({
            "page": { "pathname": "/login", "route": { "pattern": "/login" } }
        }));
        assert_eq!((id.page_label, id.pathname_template), (None, None));
    }

    #[test]
    fn only_green_states_are_present() {
        let states = [
            state("b-open", ClassificationStatus::Green),
            state("a-idle", ClassificationStatus::Green),
            state("c-half", ClassificationStatus::Yellow),
            state("d-miss", ClassificationStatus::Red),
        ];
        assert_eq!(present_among(&states), vec!["b-open", "a-idle"]);
    }

    #[test]
    fn modelled_node_from_an_evaluated_spec() {
        let node = build_node(
            &identity(Some("settings"), None),
            &SpecLookup::Evaluated {
                spec_id: "settings".into(),
                present_state_ids: vec!["b-open".into(), "a-idle".into()],
            },
        );
        assert!(node.modelled);
        assert_eq!(
            node.key(),
            "settings#a-idle,b-open",
            "states sort byte-wise"
        );
        assert!(node.validate().is_ok());
    }

    #[test]
    fn evaluated_spec_with_no_present_state_is_unmodelled_but_keeps_the_spec() {
        let node = build_node(
            &identity(Some("settings"), None),
            &SpecLookup::Evaluated {
                spec_id: "settings".into(),
                present_state_ids: vec![],
            },
        );
        assert!(!node.modelled);
        assert_eq!(node.spec_id.as_deref(), Some("settings"));
        assert_eq!(node.key(), "unmodelled:settings");
    }

    #[test]
    fn no_spec_is_unmodelled_and_prefers_the_route_template() {
        let node = build_node(
            &identity(Some("run-detail"), Some("/runs/[id]")),
            &SpecLookup::NoSpec,
        );
        assert!(!node.modelled);
        assert_eq!(node.spec_id, None);
        assert_eq!(node.key(), "unmodelled:/runs/[id]");
        assert!(node.validate().is_ok());
    }

    #[test]
    fn not_evaluable_spec_is_unmodelled() {
        let node = build_node(
            &identity(Some("p"), None),
            &SpecLookup::NotEvaluable {
                spec_id: "p".into(),
            },
        );
        assert!(!node.modelled);
        assert_eq!(node.key(), "unmodelled:p");
    }

    #[test]
    fn page_identity_never_labels_from_the_pathname() {
        let id = page_identity(&json!({ "page": { "pathname": "/search/secret" } }));
        assert_eq!(
            id.page_label, None,
            "pathname must never become a pageLabel"
        );
        assert_eq!(id.pathname_template, None);
        assert_eq!(
            id.spec_lookup_label.as_deref(),
            Some("search-secret"),
            "the pathname may still LOOK UP a spec (only stored if that spec exists)"
        );
    }

    #[test]
    fn page_identity_reads_the_control_snapshot_shape() {
        let id = page_identity(&json!({
            "activeTab": "config-log-sources",
            "page": {
                "pathname": "/x/42",
                "route": { "pattern": "/x/[id]", "patternSource": "router" },
                "pageContext": { "name": "Import / Export" }
            }
        }));
        assert_eq!(id.page_label.as_deref(), Some("config-log-sources"));
        assert_eq!(id.pathname_template.as_deref(), Some("/x/[id]"));
        assert!(!id.template_untrusted);
    }

    /// D1: the live 2026-10-09 leak. An app reported its CONCRETE path as the
    /// route pattern; without the router assertion it is dropped (fail
    /// closed) and counted, never stored.
    #[test]
    fn a_concrete_pattern_without_pattern_source_is_dropped_and_counted() {
        const SENTINEL: &str = "JP2SENTINELw4r8mv";
        for route in [
            json!({ "pattern": format!("/search/{SENTINEL}") }),
            json!({ "pattern": format!("/search/{SENTINEL}"), "patternSource": "app" }),
            json!({ "pattern": format!("/search/{SENTINEL}"), "patternSource": "Router" }),
            json!({ "pattern": format!("/search/{SENTINEL}"), "patternSource": true }),
        ] {
            let id = page_identity(&json!({
                "page": { "pathname": format!("/search/{SENTINEL}"), "route": route }
            }));
            assert_eq!(id.pathname_template, None, "{route}");
            assert!(id.template_untrusted, "{route}");
            let node = build_node(&id, &SpecLookup::NoSpec);
            assert!(!node.key().contains(SENTINEL), "{}", node.key());
            assert!(!serde_json::to_string(&node).unwrap().contains(SENTINEL));
        }
    }

    #[test]
    fn no_pattern_is_neither_stored_nor_untrusted() {
        let id = page_identity(&json!({ "page": { "route": { "patternSource": "router" } } }));
        assert_eq!(id.pathname_template, None);
        assert!(!id.template_untrusted, "nothing was dropped");
        let id = page_identity(&json!({
            "page": { "route": { "pattern": null, "patternSource": "router" } }
        }));
        assert_eq!(id.pathname_template, None);
        assert!(!id.template_untrusted);
    }

    #[test]
    fn page_identity_reads_the_semantic_snapshot_label_but_never_its_pattern() {
        let id = page_identity(&json!({
            "snapshotId": "s1",
            "page": { "pathname": "/x/42", "pageName": "Import / Export", "routePattern": "/x/42" }
        }));
        assert_eq!(id.page_label.as_deref(), Some("import-export"));
        assert!(!id.page_label.unwrap().contains('/'));
        assert_eq!(
            id.pathname_template, None,
            "the SemanticSnapshot pattern has no asserting producer (D1)"
        );
        assert!(!id.template_untrusted, "the arm is not read at all");
    }

    #[test]
    fn page_identity_refuses_a_page_name_that_mirrors_the_pathname() {
        // `usePageContext({ name: pathname })` on both snapshot shapes: the
        // runner slugs the name, so it would store `search-<secret>`.
        for snap in [
            json!({ "page": { "pathname": "/search/JP2SENTINEL",
                              "pageContext": { "name": "/search/JP2SENTINEL" } } }),
            json!({ "page": { "pathname": "/search/JP2SENTINEL",
                              "pageName": "/search/JP2SENTINEL" } }),
        ] {
            let id = page_identity(&snap);
            assert_eq!(id.page_label, None, "{snap}");
            let node = build_node(&id, &SpecLookup::NoSpec);
            assert!(!node.key().to_lowercase().contains("jp2sentinel"));
        }
    }

    #[test]
    fn element_effect_is_fail_closed() {
        // A lone declared `read` cannot vouch for an undeclared click.
        let el = json!({"actions": ["click"], "customActions": [{"id": "peek", "effect": "read"}]});
        assert_eq!(element_declared_effect(&el), None);
        // All-custom, all-read: read.
        let el = json!({"customActions": [{"id": "peek", "effect": "read"}]});
        assert_eq!(element_declared_effect(&el), Some(IrEffect::Read));
        // A declared destructive always stands.
        let el = json!({"actions": ["click"], "customActions": [
            {"id": "peek", "effect": "read"}, {"id": "wipe", "effect": "destructive"}]});
        assert_eq!(element_declared_effect(&el), Some(IrEffect::Destructive));
        // One undeclared custom action keeps a read from being trusted.
        let el = json!({"customActions": [{"id": "peek", "effect": "read"}, {"id": "x"}]});
        assert_eq!(element_declared_effect(&el), None);
        // Nothing declared.
        assert_eq!(
            element_declared_effect(&json!({"actions": ["click"]})),
            None
        );
    }

    #[test]
    fn a_folded_custom_action_is_not_a_standard_action() {
        // n1: the runner folds custom action ids into `actions`; an element
        // whose only actions are declared-read custom ones still reads `read`.
        let folded =
            json!({"actions": ["peek"], "customActions": [{"id": "peek", "effect": "read"}]});
        assert_eq!(element_declared_effect(&folded), Some(IrEffect::Read));
        let mixed = json!({"actions": ["click", "peek"], "customActions": [{"id": "peek", "effect": "read"}]});
        assert_eq!(
            element_declared_effect(&mixed),
            None,
            "click is still undeclared"
        );
    }

    #[test]
    fn the_journey_fingerprint_ignores_what_was_typed() {
        // m5: an input's value/text changes as the user types; its journey
        // fingerprint must not.
        let field = |v: &str| json!({"id": "q", "type": "input", "label": "Search", "value": v, "text": v, "actions": ["type"]});
        assert_eq!(
            journey_element_fingerprint(&field("")),
            journey_element_fingerprint(&field("secret query"))
        );
        let searchbox =
            |v: &str| json!({"id": "s", "role": "searchbox", "label": "Find", "text": v});
        assert_eq!(
            journey_element_fingerprint(&searchbox("a")),
            journey_element_fingerprint(&searchbox("b"))
        );
        // `@qontinui/ui-bridge` 0.46 kinds a role-less contenteditable
        // `textbox` (the 0.38 registry said `custom`), and a contenteditable
        // `<div>` has no implied ARIA role to fall back on.
        let editable = |v: &str| json!({"id": "n", "type": "textbox", "tagName": "div", "text": v});
        assert_eq!(
            journey_element_fingerprint(&editable("draft one")),
            journey_element_fingerprint(&editable("draft two"))
        );
        // A button's text is an app-declared label: it still counts, and the
        // co-occurrence fingerprint is untouched.
        let button = |t: &str| json!({"id": "b", "type": "button", "text": t});
        assert_ne!(
            journey_element_fingerprint(&button("Save")),
            journey_element_fingerprint(&button("Delete"))
        );
        assert_eq!(
            journey_element_fingerprint(&button("Save")),
            stable_element_fingerprint(&button("Save"))
        );
        // An unlabelled input whose ONLY name source is its value: the
        // co-occurrence fingerprint folds the value in (unchanged behaviour),
        // the journey one does not.
        let bare = |v: &str| json!({"id": "q", "type": "input", "text": v});
        assert_ne!(
            stable_element_fingerprint(&bare("a")),
            stable_element_fingerprint(&bare("b"))
        );
        assert_eq!(
            journey_element_fingerprint(&bare("a")),
            journey_element_fingerprint(&bare("b"))
        );
    }

    #[test]
    fn affordances_cover_interactive_elements_and_component_actions() {
        let snap = json!({
            "elements": [
                {"id": "btn-1", "type": "button", "label": "Save", "actions": ["click"]},
                {"id": "txt-1", "type": "text", "label": "Hello"},
                {"id": "term", "type": "div", "customActions": [{"id": "sendKeys", "effect": "write"}]}
            ],
            "components": [
                {"id": "grid", "name": "Grid", "actions": [{"id": "refresh", "effect": "read"}, {"id": "purge"}]}
            ]
        });
        let idx = extract_affordances(&snap);
        assert_eq!(
            idx.elements.len(),
            2,
            "the non-interactive text element is not an affordance"
        );
        assert!(idx.elements.contains_key("btn-1") && idx.elements.contains_key("term"));
        assert_eq!(
            idx.elements["term"].action_effects.get("sendKeys"),
            Some(&Some(IrEffect::Write))
        );
        assert_eq!(idx.component_actions.len(), 2);
        assert_eq!(
            idx.component_actions[&("grid".to_string(), "refresh".to_string())].fingerprint,
            "component:grid:refresh"
        );
        assert_eq!(idx.distinct().len(), 4);
    }

    #[test]
    fn a_media_row_advertising_the_every_element_verbs_is_not_an_affordance() {
        // `@qontinui/ui-bridge` 0.46 serves a media row the table's every-element
        // list (ui-bridge `9f373a12` `core/element-kind.ts` `EVERY_ELEMENT`)
        // where it used to serve `[]`. The digest and the frontier must not
        // start counting every image as an unexplored control because of it.
        let every_element = json!([
            "click",
            "hoverClick",
            "doubleClick",
            "rightClick",
            "middleClick",
            "sendKeys",
            "focus",
            "blur",
            "hover",
            "unhover",
            "scroll",
            "scrollIntoView",
            "drag"
        ]);
        let with_media = json!({"elements": [
            {"id": "btn", "type": "button", "label": "Save", "category": "interactive",
             "actions": every_element},
            {"id": "logo", "type": "image", "label": "Logo", "category": "media",
             "actions": every_element},
            {"id": "chart", "type": "canvas", "category": "media", "actions": every_element},
            {"id": "h1", "type": "heading", "label": "Title", "category": "content",
             "kind": "content", "actions": []}
        ]});
        let without_media = json!({"elements": [
            {"id": "btn", "type": "button", "label": "Save", "category": "interactive",
             "actions": every_element}
        ]});
        let idx = extract_affordances(&with_media);
        assert_eq!(
            idx.elements.keys().collect::<Vec<_>>(),
            vec!["btn"],
            "only the button is an affordance"
        );
        assert_eq!(
            affordance_digest(&idx),
            affordance_digest(&extract_affordances(&without_media)),
            "media and content rows leave the digest unchanged"
        );

        // A custom action on a media row IS an affordance: an app declared it.
        let declared = extract_affordances(&json!({"elements": [
            {"id": "pad", "type": "canvas", "category": "media", "actions": every_element,
             "customActions": [{"id": "draw", "effect": "write"}]}
        ]}));
        assert!(declared.elements.contains_key("pad"));
    }

    #[test]
    fn the_digest_is_order_free_and_sees_a_changed_affordance_set() {
        let a = extract_affordances(&json!({"elements": [
            {"id": "x", "label": "X", "actions": ["click"]},
            {"id": "y", "label": "Y", "actions": ["click"]}]}));
        let b = extract_affordances(&json!({"elements": [
            {"id": "y", "label": "Y", "actions": ["click"]},
            {"id": "x", "label": "X", "actions": ["click"]}]}));
        let c = extract_affordances(&json!({"elements": [
            {"id": "x", "label": "X", "actions": ["click"]}]}));
        assert_eq!(affordance_digest(&a), affordance_digest(&b));
        assert_ne!(affordance_digest(&a), affordance_digest(&c));
    }

    #[test]
    fn only_explicit_roles_and_types_are_navigation() {
        assert!(is_navigation_affordance(Some("link"), None));
        assert!(is_navigation_affordance(Some("Tab"), None));
        assert!(is_navigation_affordance(None, Some("menuitem")));
        assert!(!is_navigation_affordance(Some("button"), Some("button")));
        assert!(
            !is_navigation_affordance(None, Some("tab")),
            "tab is a ROLE arm only"
        );
    }

    #[test]
    fn distinct_dedups_by_fingerprint_keeping_the_worst_effect() {
        let mut idx = AffordanceIndex::default();
        for (id, effect) in [
            ("a", Some(IrEffect::Read)),
            ("b", Some(IrEffect::Destructive)),
        ] {
            idx.elements.insert(
                id.into(),
                ElementAffordance {
                    affordance: Affordance {
                        fingerprint: "same".into(),
                        role: None,
                        declared_effect: effect,
                        navigation: false,
                    },
                    action_effects: BTreeMap::new(),
                    offers_click: false,
                    menu_item: false,
                },
            );
        }
        let d = idx.distinct();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].declared_effect, Some(IrEffect::Destructive));
    }
}
