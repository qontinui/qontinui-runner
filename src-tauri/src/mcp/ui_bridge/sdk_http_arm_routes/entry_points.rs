//! The entry points the reader looks for: how each is called, and where it
//! takes its WS action, HTTP method and HTTP path from.

use Arg::{Absent, At, Fixed};

/// Where an entry point takes one of its three values from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arg {
    /// The 0-based argument, a method's receiver excluded.
    At(usize),
    /// A value the entry point fixes itself, whatever its caller passes.
    Fixed(&'static str),
    /// It carries none: the HTTP-only entry points have no WS action.
    Absent,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct EntryPoint {
    pub(super) callee: &'static str,
    /// Called as `receiver.callee(…)` rather than as a free fn.
    pub(super) method_call: bool,
    /// Argument count, a method's receiver excluded.
    pub(super) arity: usize,
    pub(super) action: Arg,
    pub(super) method: Arg,
    pub(super) path: Arg,
    /// The file holding the definition, relative to `src/`.
    pub(super) defined_in: &'static str,
    /// The dispatcher's own methods: nothing inside them forwards to another
    /// entry point, so their positions are checked by parameter name alone.
    pub(super) root: bool,
}

pub(super) const SDK_CLIENT: &str = "mcp/sdk_client.rs";
const APP_DISPATCH: &str = "mcp/app_dispatch.rs";
const ENGINE: &str = "exploration/engine.rs";
/// `sdk_media_override_dispatch`'s own path.
const MEDIA: &str = "/control/media/override";

const fn wrapper(
    callee: &'static str,
    arity: usize,
    action: Arg,
    method: Arg,
    path: Arg,
) -> EntryPoint {
    EntryPoint {
        callee,
        method_call: false,
        arity,
        action,
        method,
        path,
        defined_in: SDK_CLIENT,
        root: false,
    }
}

const fn root_method(
    callee: &'static str,
    defined_in: &'static str,
    arity: usize,
    action: Arg,
    method: Arg,
    path: Arg,
) -> EntryPoint {
    EntryPoint {
        callee,
        method_call: true,
        arity,
        action,
        method,
        path,
        defined_in,
        root: true,
    }
}

pub(super) const ENTRY_POINTS: &[EntryPoint] = &[
    // (state, action, ws_payload, http_method, http_path, http_body)
    wrapper("dispatch_app_request", 6, At(1), At(3), At(4)),
    wrapper("dispatch_app_request_typed", 6, At(1), At(3), At(4)),
    wrapper("dispatch_app_request_action", 6, At(1), At(3), At(4)),
    wrapper("dispatch_app_request_action_typed", 6, At(1), At(3), At(4)),
    // (state | sdk_connection | dispatcher, app_id | dispatcher, action,
    //  ws_payload, http_method, http_path, http_body)
    wrapper("dispatch_app_request_by_id", 7, At(2), At(4), At(5)),
    wrapper("dispatch_app_request_by_id_typed", 7, At(2), At(4), At(5)),
    wrapper("dispatch_app_request_typed_with", 7, At(2), At(4), At(5)),
    wrapper(
        "dispatch_app_request_action_typed_with",
        7,
        At(2),
        At(4),
        At(5),
    ),
    wrapper("dispatch_active_tagged", 7, At(2), At(4), At(5)),
    wrapper("dispatch_app_request_by_id_with", 7, At(2), At(4), At(5)),
    wrapper("dispatch_app_request_by_id_typed", 7, At(2), At(4), At(5)),
    wrapper(
        "dispatch_app_request_by_id_typed_with",
        7,
        At(2),
        At(4),
        At(5),
    ),
    wrapper(
        "dispatch_app_request_action_by_id_tagged_with",
        7,
        At(2),
        At(4),
        At(5),
    ),
    // (dispatcher, app, ws_payload, path, body): action and method are its own
    wrapper(
        "named_element_action_with",
        5,
        Fixed("executeElementAction"),
        Fixed("POST"),
        At(3),
    ),
    // (state, method, path, body): HTTP only
    wrapper("sdk_request", 4, Absent, At(1), At(2)),
    // (dispatcher, sdk_connection, action, method, payloads): the path is its own
    wrapper("sdk_media_override_dispatch", 5, At(2), At(3), Fixed(MEDIA)),
    // AppDispatcher: (app_id | sdk_connection, action, http_method, http_path, payload)
    root_method("dispatch", APP_DISPATCH, 5, At(1), At(2), At(3)),
    root_method("dispatch_active", APP_DISPATCH, 5, At(1), At(2), At(3)),
    // AppDispatcher, HTTP only: (sdk_connection, http_method, http_path, payload)
    root_method(
        "dispatch_active_http",
        APP_DISPATCH,
        4,
        Absent,
        At(1),
        At(2),
    ),
    // exploration's SdkTransport, HTTP only: (method, path, body)
    root_method("sdk_request", ENGINE, 3, Absent, At(0), At(1)),
];

/// The WS-only dispatch, counted but not a site (see the parent module's "Reach").
pub(super) const WS_ONLY: &str = "try_ws_dispatch";
