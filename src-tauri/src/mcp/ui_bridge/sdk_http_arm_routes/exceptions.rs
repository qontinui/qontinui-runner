//! The exception lists. Each entry carries its reason, and each must still
//! match something, so a fixed sender or a moved site leaves no stale excuse
//! behind.

use super::entry_points::SDK_CLIENT;
use super::{http_call, HttpCall};

/// A fn whose result is its first argument with a query appended, and
/// nothing else, so a path passed through it reads as that argument.
pub(super) struct QueryWrapper {
    pub(super) name: &'static str,
    /// Where it is defined; a same-named fn elsewhere is not it.
    pub(super) file: &'static str,
    pub(super) why: &'static str,
}

pub(super) const QUERY_ONLY_WRAPPERS: &[QueryWrapper] = &[QueryWrapper {
    name: "append_tab_id_query",
    file: SDK_CLIENT,
    why: "appends `?tabId=…` (or `&tabId=…` after an existing query) or returns the path \
          unchanged; pinned by sdk_client.rs's append_tab_id_query_* tests",
}];

/// A call shaped like `AppDispatcher::dispatch` (a 5-argument `.dispatch(…)`)
/// on another type, keyed by its receiver. Not a site: it is dropped before
/// the checks, counted, and must still match a call.
pub(super) struct OtherTypesDispatch {
    pub(super) file: &'static str,
    pub(super) func: &'static str,
    /// The receiver as written, whitespace removed.
    pub(super) receiver: &'static str,
    pub(super) why: &'static str,
}

pub(super) const OTHER_TYPES_DISPATCH: &[OtherTypesDispatch] = &[OtherTypesDispatch {
    file: "mcp/ui_bridge/relay.rs",
    func: "ui_bridge_relay_dispatch_handler",
    receiver: "state.ui_bridge_relay",
    why: "RelayRegistry::dispatch (relay.rs: binding, tab_id, action, payload, timeout), \
          the WebSocket relay to a browser tab; it has no HTTP arm",
}];

/// An HTTP arm that targets a path outside `UI_BRIDGE_ROUTES`, with why it
/// stands. NOT an allow-list for new senders: a sender is fixed when the SDK
/// route it means is unambiguous, and listed here only when it is not.
pub(super) struct NotSdkRoute {
    pub(super) file: &'static str,
    pub(super) func: &'static str,
    pub(super) method: &'static str,
    /// As compared: no query, placeholders `{}`.
    pub(super) path: &'static str,
    pub(super) why: &'static str,
}

pub(super) const NOT_SDK_ROUTES: &[NotSdkRoute] = &[
    NotSdkRoute {
        file: SDK_CLIENT,
        func: "handle_health",
        method: "GET",
        path: "/health",
        why: "served by every SDK adapter beside the table (express.ts, standalone.ts, \
              nextjs.ts), not as a UI_BRIDGE_ROUTES entry",
    },
    NotSdkRoute {
        file: SDK_CLIENT,
        func: "handle_tabs",
        method: "GET",
        path: "/tabs",
        why: "served beside the table by the Next.js adapter only (nextjs.ts \
              `path === '/tabs'`); an Express or standalone app answers 404. Owned by \
              plan-library follow-up 538d9b75-7f42-4053-902b-1e7ff49970b9",
    },
    NotSdkRoute {
        file: SDK_CLIENT,
        func: "proxy_auto_endpoint",
        method: "POST",
        path: "/auto/{}",
        why: "the ui-bridge-auto proxy (eight /sdk/auto/* routes); no package in the \
              ui-bridge checkout serves /auto/*",
    },
    NotSdkRoute {
        file: SDK_CLIENT,
        func: "handle_diagnose_stuck",
        method: "POST",
        path: "/control/diagnose-stuck",
        why: "no SDK route serves it; the screenshot-era /control/diagnose-stuck-screen was \
              superseded by /vision/{capture,annotate,diff,raw,cache,health}, and no \
              /vision/* route is a drop-in for it, so this sender needs a delete-or-retarget \
              decision. Owned by plan-library follow-up \
              78dc4ad2-e98b-4ef7-9cd1-b2b3d8fd15f8",
    },
    NotSdkRoute {
        file: "mcp/app_discovery.rs",
        func: "dispatch_to_app_inner",
        method: "POST",
        path: "/dispatch",
        why: "the wrapper framework's generic `{action, params}` envelope for \
              /ui-bridge/apps/:appId/dispatch, served by @qontinui/ui-bridge-wrapper's \
              manifest-only server (packages/ui-bridge-wrapper/src/manifest-only.ts), not \
              by an SDK route",
    },
];

/// WS actions whose HTTP twin is a differently named handler doing the same
/// thing: `(ws action, http handler, reason)`.
pub(super) const HTTP_BINDING_ALIASES: &[(&str, &str, &str)] = &[(
    "executeComponentAction",
    "invokeComponentAction",
    "types.ts documents invokeComponentAction as `the HTTP binding of executeComponentAction` \
     (ids from the URL), and relay-handlers' invokeComponentAction relays executeComponentAction",
)];

/// A site the reader cannot read, with what it sends stated here instead.
pub(super) struct HandResolved {
    pub(super) file: &'static str,
    /// The enclosing fn.
    pub(super) func: &'static str,
    /// The path argument as written, whitespace removed.
    pub(super) path_arg: &'static str,
    pub(super) why: &'static str,
    pub(super) sends: Vec<HttpCall>,
    /// `(file, fn, needle)`: that fn's source, whitespace removed, contains
    /// the needle. Ties each statement to the code it describes.
    pub(super) evidence: Vec<(&'static str, &'static str, &'static str)>,
}

pub(super) fn hand_resolved() -> Vec<HandResolved> {
    use super::super::text_visibility;
    use crate::mcp::element_state_projection::StateProjection;
    let projected = StateProjection::from_raw_query(Some("properties=a"))
        .ok()
        .flatten()
        .expect("a one-key projection parses")
        .http_path("{}");
    vec![
        HandResolved {
            file: SDK_CLIENT,
            func: "handle_element_state",
            path_arg: "&p.http_path(&id)",
            why: "the projection arm's path is StateProjection::http_path, computed here from it",
            sends: vec![http_call("GET", &projected, Some("getElementState"))],
            evidence: vec![(
                SDK_CLIENT,
                "handle_element_state",
                "\"getElementState\",p.ws_payload(&id),Method::GET,&p.http_path(&id),",
            )],
        },
        HandResolved {
            file: SDK_CLIENT,
            func: "sdk_text_visibility",
            path_arg: "text_visibility::SDK_PATH",
            why: "action and path are text_visibility's constants, read here from them",
            sends: vec![http_call(
                "POST",
                text_visibility::SDK_PATH,
                Some(text_visibility::SDK_ACTION),
            )],
            evidence: vec![(
                SDK_CLIENT,
                "sdk_text_visibility",
                "text_visibility::SDK_ACTION,Method::POST,text_visibility::SDK_PATH,",
            )],
        },
        HandResolved {
            file: "mcp/ui_bridge/effects.rs",
            func: "ui_bridge_effects_recent_handler",
            path_arg: "&path",
            why: "the path is build_sdk_path's, whose two arms differ only in the query",
            sends: vec![http_call("GET", "/effects/recent", None)],
            evidence: vec![
                (
                    "mcp/ui_bridge/effects.rs",
                    "ui_bridge_effects_recent_handler",
                    "letpath=build_sdk_path(query.limit);matchsdk_request(&state,Method::GET,&path,None)",
                ),
                (
                    "mcp/ui_bridge/effects.rs",
                    "build_sdk_path",
                    "matchlimit{Some(limit)=>format!(\"/effects/recent?limit={}\",limit),None=>\"/effects/recent\".to_string(),}",
                ),
            ],
        },
        HandResolved {
            file: "mcp/app_discovery.rs",
            func: "dispatch_to_app_inner",
            path_arg: "\"/dispatch\"",
            why: "the WS action is the caller's (`req.action`), so there is none to compare; \
                  the HTTP arm is fixed",
            sends: vec![http_call("POST", "/dispatch", None)],
            evidence: vec![(
                "mcp/app_discovery.rs",
                "dispatch_to_app_inner",
                ".dispatch(app_id,&req.action,Method::POST,\"/dispatch\",payload)",
            )],
        },
    ]
}
