//! Windows Java Access Bridge (JAB) adapter.
//!
//! Wraps `WindowsAccessBridge-64.dll` via dynamic loading (`libloading`) so the
//! runner can still build and run on machines where the JAB runtime isn't
//! installed. JAB ships with the JDK and is the only way to reach the
//! accessibility tree of Java Swing/AWT applications (IntelliJ IDEA, Android
//! Studio, NetBeans, legacy SWT apps, …) — Windows UIA treats those windows as
//! opaque `SunAwtFrame` / `SWT_Window0` HWNDs with no child elements.
//!
//! # Scope (Phase 3)
//!
//! - Load `WindowsAccessBridge-64.dll` at runtime; return actionable errors if
//!   the DLL or `jabswitch` is missing.
//! - Connect to a target window (resolved by title / PID via EnumWindows) as
//!   long as `isJavaWindow()` returns true for it.
//! - Walk the accessible-context tree, mapping JAB roles + state strings to
//!   [`UnifiedRole`] and [`UnifiedState`].
//! - Dispatch `Invoke` (→ `doAccessibleActions("click")`, or the mouse for an
//!   element without a click action), `CoordinateClick` (→ the mouse) and
//!   `Value` (→ `setTextContents`) interactions. Other patterns return structured
//!   "not supported in this phase" errors rather than panicking.
//!
//! # Known limitations (tracked for Phase 3 follow-up)
//!
//! - **No event subscription** — JAB's event callbacks require an installed
//!   Windows message pump and per-event C ABI trampolines. `subscribe_events`
//!   returns `Ok(None)`.
//! - **64-bit DLL only** — targeting a 32-bit JVM from a 64-bit runner is not
//!   supported. The 32-bit DLL name is defined as a constant for future work
//!   but the cross-arch bridging (out-of-process helper + IPC) is out of scope
//!   for this phase.
//! - **A click that opens a modal dialog is reported as failed.** Java performs
//!   the action before it answers, so the answer comes after the dialog closes,
//!   and the DLL gives up after a few seconds.
//! - **JAB strings are UTF-16** with a fixed 1024-wchar cap (256 for roles,
//!   states and action names); extremely long labels get truncated by JAB
//!   itself before we see them.

#![cfg(target_os = "windows")]

use std::ffi::OsStr;
use std::os::raw::{c_int, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use async_trait::async_trait;
use libloading::{Library, Symbol};
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumWindows, GetClassNameW, GetMessageW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible, MSG,
};

use super::super::events::A11yEvent;
use super::super::model::{
    InteractionPattern, NodeSource, TriBool, UnifiedBounds, UnifiedNode, UnifiedRole, UnifiedState,
};
use super::super::traits::{
    ConnectionTarget, InteractionParams, InteractionResult, PlatformAdapter,
};
use super::dll_calls::{run_alone, run_walk, DllLock, Stopped, Walk, WalkLimits};
use super::java_refs::JavaRefs;
use super::mouse::click_middle;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ---------------------------------------------------------------------------
// FFI types & constants
// ---------------------------------------------------------------------------

/// Opaque JAB "accessible context" handle. In the real DLL this is a `jobject`
/// cast to a machine-word pointer; we treat it as an opaque `i64` and hand it
/// back to the DLL unchanged.
type AccessibleContext = i64;

/// JVM identifier as returned by `getAccessibleContextFromHWND`. Also opaque —
/// the caller hands it back to subsequent JAB calls for the same element.
/// The header declares it `long`, which has 32 bits on Windows.
type VmId = i32;

/// JAB boolean — `int` at the ABI boundary (nonzero = true).
type JabBool = c_int;

/// `MAX_STRING_SIZE` and `SHORT_STRING_SIZE` of JAB's `AccessBridgePackages.h`,
/// in wchars. The DLL fills the structs below, so a smaller value here makes it
/// write past their end.
const MAX_STRING_SIZE: usize = 1024;
const SHORT_STRING_SIZE: usize = 256;

/// 64-bit DLL name. The runner itself is 64-bit, so we use this when targeting
/// a 64-bit JVM.
const DLL_NAME_64: &str = "WindowsAccessBridge-64.dll";

/// 32-bit DLL name — declared for completeness. Attaching to a 32-bit JVM from
/// a 64-bit process is not supported in this phase; see module docs.
#[allow(dead_code)]
const DLL_NAME_32: &str = "WindowsAccessBridge-32.dll";

/// Mirror of JAB's `AccessibleContextInfo` struct (`AccessBridgePackages.h`).
///
/// Layout is wire-compatible with the 64-bit JAB DLL. Fields we don't read are
/// still declared so that the DLL writes into valid memory.
#[repr(C)]
#[derive(Clone, Copy)]
struct AccessibleContextInfo {
    name: [u16; MAX_STRING_SIZE],
    description: [u16; MAX_STRING_SIZE],
    role: [u16; SHORT_STRING_SIZE],
    role_en_us: [u16; SHORT_STRING_SIZE],
    states: [u16; SHORT_STRING_SIZE],
    states_en_us: [u16; SHORT_STRING_SIZE],
    index_in_parent: i32,
    children_count: i32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    accessible_component: i32,
    accessible_action: i32,
    accessible_selection: i32,
    accessible_text: i32,
    accessible_interfaces: i32,
}

impl Default for AccessibleContextInfo {
    fn default() -> Self {
        // All-zero is a legal starting value; the DLL overwrites it on a
        // successful call.
        // SAFETY: `AccessibleContextInfo` is a `#[repr(C)]` struct containing
        // only POD fields (integer arrays + i32s), so an all-zero bit pattern
        // is a valid instance.
        unsafe { std::mem::zeroed() }
    }
}

/// Maximum number of actions per `AccessibleActions` block. JAB's header uses
/// 256; we keep the same cap.
const MAX_ACTION_INFO: usize = 256;
const MAX_ACTIONS_TO_DO: usize = 32;

/// Single action descriptor.
#[repr(C)]
#[derive(Clone, Copy)]
struct AccessibleActionInfo {
    name: [u16; SHORT_STRING_SIZE],
}

impl Default for AccessibleActionInfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// Full list of actions available on an element.
#[repr(C)]
struct AccessibleActions {
    actions_count: i32,
    action_info: [AccessibleActionInfo; MAX_ACTION_INFO],
}

impl Default for AccessibleActions {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// Sequence of actions to perform (usually just one — "click").
#[repr(C)]
struct AccessibleActionsToDo {
    actions_count: i32,
    actions: [AccessibleActionInfo; MAX_ACTIONS_TO_DO],
}

impl Default for AccessibleActionsToDo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

// The sizes of the header's structs.
const _: () = {
    assert!(std::mem::size_of::<AccessibleContextInfo>() == 6188);
    assert!(std::mem::size_of::<AccessibleActions>() == 131_076);
    assert!(std::mem::size_of::<AccessibleActionsToDo>() == 16_388);
};

// ---------------------------------------------------------------------------
// Function signatures for the JAB DLL exports we use
// ---------------------------------------------------------------------------
//
// Each signature matches the `extern "C"` declaration in `AccessBridgePackages.h`.
// We load them by name via `libloading::Library::get`. Names use the exact
// capitalization from the JDK headers — the `#[no_mangle]` exports from JAB
// are case-sensitive.

type FnWindowsRun = unsafe extern "C" fn();
type FnIsJavaWindow = unsafe extern "C" fn(hwnd: HWND) -> JabBool;
type FnGetAccessibleContextFromHWND =
    unsafe extern "C" fn(hwnd: HWND, vm_id: *mut VmId, ac: *mut AccessibleContext) -> JabBool;
type FnReleaseJavaObject = unsafe extern "C" fn(vm_id: VmId, obj: AccessibleContext);
type FnGetAccessibleContextInfo = unsafe extern "C" fn(
    vm_id: VmId,
    ac: AccessibleContext,
    info: *mut AccessibleContextInfo,
) -> JabBool;
type FnGetAccessibleChildFromContext =
    unsafe extern "C" fn(vm_id: VmId, ac: AccessibleContext, index: i32) -> AccessibleContext;
type FnGetAccessibleActions = unsafe extern "C" fn(
    vm_id: VmId,
    ac: AccessibleContext,
    out: *mut AccessibleActions,
) -> JabBool;
type FnDoAccessibleActions = unsafe extern "C" fn(
    vm_id: VmId,
    ac: AccessibleContext,
    actions: *const AccessibleActionsToDo,
    failure: *mut i32,
) -> JabBool;
type FnSetTextContents =
    unsafe extern "C" fn(vm_id: VmId, ac: AccessibleContext, text: *const u16) -> JabBool;

// ---------------------------------------------------------------------------
// Bundled DLL function pointers
// ---------------------------------------------------------------------------

/// The one loaded DLL of this process, shared by every [`JabAdapter`]. It is
/// never unloaded: Java's JVM state is tied to the DLL, so an adapter that
/// disconnects must not take it away from the others.
static SHARED_DLL: Mutex<Option<Arc<JabDll>>> = Mutex::new(None);

/// Held during every call into the DLL. Its documentation does not say that it
/// may be called from several threads at once, and several connections use it.
static JAB_CALLS: DllLock = DllLock::const_new(());

/// For reading a tree, and for releasing the references of one.
const WALK_LIMITS: WalkLimits = WalkLimits {
    total: Duration::from_secs(60),
    slow: Duration::from_secs(1),
    slow_failures: 3,
};

/// How long after loading the DLL a failed connect is tried again, and how long
/// to wait between two tries.
const JVM_ANSWER_TIME: Duration = Duration::from_secs(3);
const RETRY_PAUSE: Duration = Duration::from_millis(100);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds the loaded DLL plus resolved symbols. See [`JabDll::shared`].
struct JabDll {
    /// Keep the library alive — symbols reference into this allocation.
    _library: Library,
    loaded_at: Instant,
    windows_run: unsafe extern "C" fn(),
    is_java_window: FnIsJavaWindow,
    get_accessible_context_from_hwnd: FnGetAccessibleContextFromHWND,
    release_java_object: FnReleaseJavaObject,
    get_accessible_context_info: FnGetAccessibleContextInfo,
    get_accessible_child_from_context: FnGetAccessibleChildFromContext,
    get_accessible_actions: FnGetAccessibleActions,
    do_accessible_actions: FnDoAccessibleActions,
    set_text_contents: FnSetTextContents,
}

// SAFETY: The underlying DLL stores no per-thread state we access. Its window
// lives on the thread `JabDll::start` keeps, and calls are made one at a time
// under `JAB_CALLS`. We therefore treat the resolved function pointers as
// Send + Sync.
unsafe impl Send for JabDll {}
unsafe impl Sync for JabDll {}

impl JabDll {
    /// The process-wide DLL, loaded on first use. A failed load is not
    /// remembered, so enabling the bridge later works without a restart.
    fn shared() -> anyhow::Result<Arc<Self>> {
        let mut slot = lock(&SHARED_DLL);
        if let Some(dll) = slot.as_ref() {
            return Ok(dll.clone());
        }
        let dll = Self::start()?;
        *slot = Some(dll.clone());
        Ok(dll)
    }

    /// Whether the DLL was loaded so recently that a running JVM may not have
    /// answered it yet. Until it has, its windows are not known as Java windows.
    fn is_new() -> bool {
        lock(&SHARED_DLL)
            .as_ref()
            .is_some_and(|dll| dll.loaded_at.elapsed() < JVM_ANSWER_TIME)
    }

    /// Load the DLL and call `Windows_run()`, which Java Access Bridge requires
    /// once per process before any other call. It makes a window that JVMs send
    /// messages to, and Windows destroys a window with the thread that made it.
    /// So that thread stays, and handles the messages, for the life of the
    /// process; a thread of the blocking pool would end when idle.
    fn start() -> anyhow::Result<Arc<Self>> {
        let (started, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("java-access-bridge".to_string())
            .spawn(move || {
                let dll = match Self::load() {
                    Ok(dll) => Arc::new(dll),
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                unsafe { (dll.windows_run)() };
                let _ = started.send(Ok(dll));

                let mut message = MSG::default();
                while unsafe { GetMessageW(&mut message, HWND::default(), 0, 0) }.0 > 0 {
                    unsafe { DispatchMessageW(&message) };
                }
            })
            .context("Failed to start the Java Access Bridge thread")?;
        result
            .recv()
            .context("The Java Access Bridge thread ended while loading")?
    }

    /// Try to load `WindowsAccessBridge-64.dll` from the system search path.
    ///
    /// Returns a structured error if the DLL can't be found or doesn't expose
    /// the expected entry points — both of which usually mean the user needs
    /// to run `jabswitch -enable` and/or install a JRE that ships JAB.
    fn load() -> anyhow::Result<Self> {
        let lib = unsafe { Library::new(OsStr::new(DLL_NAME_64)) }.with_context(|| {
            format!(
                "Failed to load {DLL_NAME_64}. Ensure a 64-bit JRE is installed and \
                 `jabswitch -enable` has been run (ships with the JDK)."
            )
        })?;

        // Resolve each symbol. We copy them out into plain function pointers
        // so the caller doesn't have to juggle `Symbol<'_>` lifetimes.
        unsafe {
            let windows_run = get_sym::<FnWindowsRun>(&lib, b"Windows_run\0")?;
            let is_java_window = get_sym::<FnIsJavaWindow>(&lib, b"isJavaWindow\0")?;
            let get_accessible_context_from_hwnd =
                get_sym::<FnGetAccessibleContextFromHWND>(&lib, b"getAccessibleContextFromHWND\0")?;
            let release_java_object = get_sym::<FnReleaseJavaObject>(&lib, b"releaseJavaObject\0")?;
            let get_accessible_context_info =
                get_sym::<FnGetAccessibleContextInfo>(&lib, b"getAccessibleContextInfo\0")?;
            let get_accessible_child_from_context = get_sym::<FnGetAccessibleChildFromContext>(
                &lib,
                b"getAccessibleChildFromContext\0",
            )?;
            let get_accessible_actions =
                get_sym::<FnGetAccessibleActions>(&lib, b"getAccessibleActions\0")?;
            let do_accessible_actions =
                get_sym::<FnDoAccessibleActions>(&lib, b"doAccessibleActions\0")?;
            let set_text_contents = get_sym::<FnSetTextContents>(&lib, b"setTextContents\0")?;

            Ok(Self {
                _library: lib,
                loaded_at: Instant::now(),
                windows_run,
                is_java_window,
                get_accessible_context_from_hwnd,
                release_java_object,
                get_accessible_context_info,
                get_accessible_child_from_context,
                get_accessible_actions,
                do_accessible_actions,
                set_text_contents,
            })
        }
    }
}

/// Helper: resolve a symbol by byte-slice name and copy it out of the Symbol
/// wrapper. The returned function pointer outlives the `Symbol<'_>` because
/// the `Library` itself is kept alive inside `JabDll`.
unsafe fn get_sym<T: Copy>(lib: &Library, name: &[u8]) -> anyhow::Result<T> {
    let sym: Symbol<'_, T> = lib.get(name).with_context(|| {
        format!(
            "JAB DLL is missing export `{}` — DLL version mismatch?",
            String::from_utf8_lossy(name).trim_end_matches('\0')
        )
    })?;
    Ok(*sym)
}

// ---------------------------------------------------------------------------
// Wide-string helpers
// ---------------------------------------------------------------------------

/// Decode a UTF-16 slice, stopping at the first NUL.
fn decode_utf16_z(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Encode a Rust `&str` as a NUL-terminated UTF-16 vector suitable for passing
/// to JAB.
fn encode_utf16_z(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

// ---------------------------------------------------------------------------
// Handle table
// ---------------------------------------------------------------------------

/// `(vm_id, accessible_context)` pair for a live JAB element. Each pair is
/// released once via `releaseJavaObject`; see [`JavaRefs`].
#[derive(Clone, Copy)]
struct JabHandle {
    vm_id: VmId,
    ac: AccessibleContext,
}

// SAFETY: these are opaque integer IDs; the DLL synchronizes access internally.
unsafe impl Send for JabHandle {}
unsafe impl Sync for JabHandle {}

// ---------------------------------------------------------------------------
// Role & state mapping
// ---------------------------------------------------------------------------

/// Map a JAB role string (always English when read from `role_en_US`) to a
/// [`UnifiedRole`]. The strings come straight from
/// `javax.accessibility.AccessibleRole` — see OpenJDK `AccessibleRole.java`.
///
/// Anything not listed returns [`UnifiedRole::Unknown`] so callers can still
/// render the element in the tree with a pass-through role label.
fn map_jab_role(role: &str) -> UnifiedRole {
    match role.trim().to_ascii_lowercase().as_str() {
        "push button" => UnifiedRole::Button,
        "toggle button" => UnifiedRole::Button,
        "text" => UnifiedRole::Edit,
        "password text" => UnifiedRole::Edit,
        "check box" => UnifiedRole::Checkbox,
        "radio button" => UnifiedRole::Radio,
        "combo box" => UnifiedRole::Combobox,
        "list" => UnifiedRole::List,
        "list item" => UnifiedRole::Listitem,
        "tree" => UnifiedRole::Tree,
        "tree node" | "tree item" => UnifiedRole::Treeitem,
        "menu bar" => UnifiedRole::Menubar,
        "menu" => UnifiedRole::Menu,
        "menu item" => UnifiedRole::Menuitem,
        "check box menu item" => UnifiedRole::Menuitemcheckbox,
        "radio button menu item" => UnifiedRole::Menuitemradio,
        "popup menu" => UnifiedRole::Menu,
        "tool bar" => UnifiedRole::Toolbar,
        "page tab list" | "tabbed pane" => UnifiedRole::Tablist,
        "page tab" => UnifiedRole::Tab,
        "label" => UnifiedRole::StaticText,
        "scroll bar" => UnifiedRole::Scrollbar,
        "scroll pane" => UnifiedRole::Pane,
        "slider" => UnifiedRole::Slider,
        "split pane" => UnifiedRole::Pane,
        "table" => UnifiedRole::Table,
        "table cell" => UnifiedRole::Cell,
        "column header" => UnifiedRole::Columnheader,
        "row header" => UnifiedRole::Rowheader,
        "frame" => UnifiedRole::Window,
        "dialog" => UnifiedRole::Dialog,
        "tool tip" => UnifiedRole::Tooltip,
        "panel" => UnifiedRole::Pane,
        "progress bar" => UnifiedRole::Progressbar,
        "separator" => UnifiedRole::Separator,
        "status bar" => UnifiedRole::Status,
        "title bar" => UnifiedRole::Titlebar,
        "layered pane" => UnifiedRole::Pane,
        "root pane" => UnifiedRole::Pane,
        "glass pane" => UnifiedRole::Pane,
        "internal frame" => UnifiedRole::Window,
        "desktop pane" => UnifiedRole::Pane,
        "option pane" => UnifiedRole::Dialog,
        "window" => UnifiedRole::Window,
        "viewport" => UnifiedRole::Region,
        "hyperlink" => UnifiedRole::Hyperlink,
        "icon" => UnifiedRole::Img,
        "header" => UnifiedRole::Rowgroup,
        "footer" => UnifiedRole::Contentinfo,
        "paragraph" => UnifiedRole::Paragraph,
        "editbar" => UnifiedRole::Edit,
        "progress monitor" => UnifiedRole::Progressbar,
        "spin box" => UnifiedRole::Spinbutton,
        "ruler" => UnifiedRole::Separator,
        _ => UnifiedRole::Unknown,
    }
}

/// Parse JAB's comma-separated state string (e.g. `"focusable,enabled,visible,showing"`)
/// into a [`UnifiedState`]. Unknown tokens are ignored.
fn parse_jab_states(states: &str) -> UnifiedState {
    let mut out = UnifiedState::default();

    let mut has_checkable = false;
    let mut is_checked = false;
    let mut has_expandable = false;
    let mut is_expanded = false;
    let mut has_selectable = false;
    let mut is_selected = false;
    let mut is_pressed = false;

    for raw in states.split(',') {
        let tok = raw.trim().to_ascii_lowercase();
        match tok.as_str() {
            "focused" => out.is_focused = true,
            "focusable" => out.is_focusable = true,
            "enabled" => {}
            "unavailable" | "disabled" => out.is_disabled = true,
            "visible" | "showing" => {}
            "invisible" | "hidden" => out.is_hidden = true,
            "editable" => out.is_editable = true,
            "read only" | "readonly" => out.is_readonly = true,
            "required" => out.is_required = true,
            "multiselectable" => out.is_multiselectable = true,
            "modal" => out.is_modal = true,
            // Tri-state flavours — JAB emits `"checkable"` alongside
            // `"checked"` when the box is actually ticked; same pattern for
            // selectable / expandable.
            "checkable" => has_checkable = true,
            "checked" => {
                has_checkable = true;
                is_checked = true;
            }
            "expandable" | "collapsible" => has_expandable = true,
            "expanded" => {
                has_expandable = true;
                is_expanded = true;
            }
            "collapsed" => {
                has_expandable = true;
                is_expanded = false;
            }
            "selectable" => has_selectable = true,
            "selected" => {
                has_selectable = true;
                is_selected = true;
            }
            "pressed" | "armed" => is_pressed = true,
            _ => {}
        }
    }

    out.is_checked = if has_checkable {
        TriBool::from_option(Some(is_checked))
    } else {
        TriBool::NotApplicable
    };
    out.is_expanded = if has_expandable {
        TriBool::from_option(Some(is_expanded))
    } else {
        TriBool::NotApplicable
    };
    out.is_selected = if has_selectable {
        TriBool::from_option(Some(is_selected))
    } else {
        TriBool::NotApplicable
    };
    out.is_pressed = if is_pressed {
        TriBool::True
    } else {
        TriBool::NotApplicable
    };
    out
}

/// Which of an element's actions is the click, if one is.
///
/// A button's only action is the click, and its name can be translated. That
/// does not hold for other elements: a text field has all its editor commands
/// as actions, such as "cut", and a tree node's only action expands it.
fn click_action(names: &[String], role: UnifiedRole) -> Option<usize> {
    names
        .iter()
        .position(|name| name.eq_ignore_ascii_case("click"))
        .or_else(|| {
            let acts_as_button = matches!(
                role,
                UnifiedRole::Button
                    | UnifiedRole::Checkbox
                    | UnifiedRole::Radio
                    | UnifiedRole::Combobox
                    | UnifiedRole::Hyperlink
                    | UnifiedRole::Menu
                    | UnifiedRole::Menuitem
                    | UnifiedRole::Menuitemcheckbox
                    | UnifiedRole::Menuitemradio
            );
            (names.len() == 1 && acts_as_button).then_some(0)
        })
}

/// Derive the list of [`InteractionPattern`]s an element supports from its
/// context-info interface flags.
fn patterns_for(info: &AccessibleContextInfo, role: UnifiedRole) -> Vec<InteractionPattern> {
    let mut out = Vec::new();
    if info.accessible_action != 0 {
        out.push(InteractionPattern::Invoke);
    }
    // Editable text fields accept `setTextContents` regardless of whether the
    // action interface is populated.
    if matches!(
        role,
        UnifiedRole::Edit | UnifiedRole::Textbox | UnifiedRole::Searchbox
    ) || info.accessible_text != 0
    {
        out.push(InteractionPattern::Value);
    }
    if info.accessible_selection != 0 {
        out.push(InteractionPattern::Selection);
    }
    if info.accessible_component != 0 {
        out.push(InteractionPattern::CoordinateClick);
    }
    out
}

// ---------------------------------------------------------------------------
// Window enumeration helpers (find a Java HWND from title / PID)
// ---------------------------------------------------------------------------

/// State passed into the `EnumWindows` callback. We stash the requested target
/// plus the first matching HWND we find.
struct EnumContext {
    target: EnumTarget,
    found: Option<HWND>,
}

enum EnumTarget {
    Title(String),
    Pid(u32),
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut EnumContext);

    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }

    match &ctx.target {
        EnumTarget::Title(needle) => {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return BOOL(1);
            }
            let mut buf = vec![0u16; (len + 1) as usize];
            let got = GetWindowTextW(hwnd, &mut buf);
            if got <= 0 {
                return BOOL(1);
            }
            let title = String::from_utf16_lossy(&buf[..got as usize]);
            if title.to_lowercase().contains(&needle.to_lowercase()) {
                ctx.found = Some(hwnd);
                return BOOL(0);
            }
        }
        EnumTarget::Pid(pid) => {
            let mut win_pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
            if win_pid == *pid {
                ctx.found = Some(hwnd);
                return BOOL(0);
            }
        }
    }
    BOOL(1)
}

fn find_window(target: EnumTarget) -> Option<HWND> {
    let mut ctx = EnumContext {
        target,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM(&mut ctx as *mut EnumContext as isize),
        );
    }
    ctx.found
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// Windows Java Access Bridge adapter.
///
/// Every call into the DLL can wait for the Java application, so it runs on a
/// blocking thread (see [`super::dll_calls`]) and never on a runtime worker.
#[derive(Default)]
pub struct JabAdapter {
    connection: Option<Arc<JabConnection>>,
}

/// What the adapter holds of one Java window. The Java references are released
/// in the background once it is dropped.
struct JabConnection {
    dll: Arc<JabDll>,
    window: JavaWindow,
    refs: Mutex<JavaRefs<JabHandle>>,
    next_ref: AtomicU64,
}

impl JabAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    fn connection(&self) -> anyhow::Result<Arc<JabConnection>> {
        self.connection
            .clone()
            .context("JAB adapter is not connected")
    }
}

/// The top-level window of a connection, as a number so that any thread may
/// hold it.
#[derive(Clone, Copy)]
struct JavaWindow(isize);

impl JavaWindow {
    /// Whether Windows considers the application hung. `false` for a window
    /// that is gone.
    fn is_hung(self) -> bool {
        unsafe { IsHungAppWindow(HWND(self.0 as *mut c_void)) }.as_bool()
    }
}

fn stopped_error(stopped: Stopped) -> anyhow::Error {
    anyhow!("Reading the Java window was stopped: {stopped}")
}

/// Release `handles` of `window` without waiting for it. The rest is left, and
/// ends with its JVM, when the application hangs or answers slowly, or when the
/// calls took as long as [`WALK_LIMITS`] allows.
fn release_in_background(dll: Arc<JabDll>, window: JavaWindow, handles: Vec<JabHandle>) {
    if handles.is_empty() {
        return;
    }
    let release = move || {
        let walk = Walk::unattended(&JAB_CALLS, WALK_LIMITS);
        for handle in handles {
            // A release may wait for the application without a time limit, and
            // would keep the DLL from every other connection meanwhile. Asked
            // during the turn, because waiting for it can take a while.
            let mut hung = false;
            let released = walk.call_unanswered(|| {
                hung = window.is_hung();
                if !hung {
                    unsafe { (dll.release_java_object)(handle.vm_id, handle.ac) };
                }
            });
            if hung {
                debug!("Some Java references were not released: the application hangs");
                return;
            }
            if let Err(stopped) = released {
                debug!("Some Java references were not released: {stopped}");
                return;
            }
        }
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        drop(spawn_blocking_tracked(release));
    } else {
        release();
    }
}

impl JabConnection {
    /// Connect to the Java window of `target`. The caller has the DLL to itself.
    fn open(target: ConnectionTarget) -> anyhow::Result<Self> {
        let dll = JabDll::shared()?;

        // Resolve the target to an HWND.
        let hwnd: HWND = match target {
            ConnectionTarget::WindowTitle(title) => {
                find_window(EnumTarget::Title(title.clone()))
                    .ok_or_else(|| anyhow!("No visible window matches title {title:?}"))?
            }
            ConnectionTarget::ProcessId(pid) => find_window(EnumTarget::Pid(pid))
                .ok_or_else(|| anyhow!("No visible window found for PID {pid}"))?,
            ConnectionTarget::Desktop => {
                bail!(
                    "JAB adapter does not support Desktop target — connect by window title \
                     or PID to a running Java application instead"
                )
            }
        };

        // Confirm it's a Java window.
        let is_java = unsafe { (dll.is_java_window)(hwnd) };
        if is_java == 0 {
            bail!(
                "HWND {:?} is not a Java window. JAB only sees Swing/AWT frames; use the UIA \
                 adapter for other apps.",
                hwnd.0
            );
        }

        // Grab the root accessible context.
        let mut vm_id: VmId = 0;
        let mut ac: AccessibleContext = 0;
        let got = unsafe { (dll.get_accessible_context_from_hwnd)(hwnd, &mut vm_id, &mut ac) };
        if got == 0 || ac == 0 {
            bail!(
                "getAccessibleContextFromHWND failed for Java window {:?} — is assistive \
                 technology enabled? Try `jabswitch -enable`.",
                hwnd.0
            );
        }

        debug!(hwnd = ?hwnd.0, vm_id, "JAB adapter connected");
        Ok(Self {
            dll,
            window: JavaWindow(hwnd.0 as isize),
            refs: Mutex::new(JavaRefs::new(JabHandle { vm_id, ac })),
            next_ref: AtomicU64::new(1),
        })
    }

    fn alloc_ref(&self) -> String {
        let id = self.next_ref.fetch_add(1, Ordering::Relaxed);
        format!("@e{id}")
    }

    fn capture_tree(
        &self,
        walk: &Walk,
        max_depth: Option<u32>,
        include_hidden: bool,
    ) -> anyhow::Result<UnifiedNode> {
        // Old element handles would reference a stale tree after a repaint.
        // Taken during a turn, so that a capture given up before it began does
        // not take those of a later one.
        let old = walk
            .call(|| Some(lock(&self.refs).take_elements()))
            .map_err(stopped_error)?
            .unwrap_or_default();
        release_in_background(self.dll.clone(), self.window, old);
        self.next_ref.store(1, Ordering::Relaxed);

        let root = lock(&self.refs)
            .root()
            .context("No JAB root context — not connected")?;
        self.build_node(walk, root, 0, max_depth, include_hidden)
            .map_err(stopped_error)?
            .context("JAB root produced no tree (hidden or inaccessible?)")
    }

    /// Build a tree node for the given `(vm_id, ac)` handle, or `None` if it is
    /// hidden or cannot be read. The handle of an element is stored in any case,
    /// and released by the next capture or with the connection. The root (depth
    /// 0) stays with the connection.
    fn build_node(
        &self,
        walk: &Walk,
        handle: JabHandle,
        depth: u32,
        max_depth: Option<u32>,
        include_hidden: bool,
    ) -> Result<Option<UnifiedNode>, Stopped> {
        let dll = &self.dll;
        let handle_id = if depth == 0 {
            lock(&self.refs).root_id()
        } else {
            lock(&self.refs).add_element(handle)
        };

        let mut info = AccessibleContextInfo::default();
        let read = walk.call(|| {
            let ok =
                unsafe { (dll.get_accessible_context_info)(handle.vm_id, handle.ac, &mut info) };
            (ok != 0).then_some(())
        })?;
        if read.is_none() {
            return Ok(None);
        }

        let role_str = decode_utf16_z(&info.role_en_us);
        let role = map_jab_role(&role_str);
        let states_str = decode_utf16_z(&info.states_en_us);
        let state = parse_jab_states(&states_str);

        if state.is_hidden && !include_hidden {
            return Ok(None);
        }

        let name_str = decode_utf16_z(&info.name);
        let name = if name_str.is_empty() {
            None
        } else {
            Some(name_str)
        };
        let desc_str = decode_utf16_z(&info.description);
        let description = if desc_str.is_empty() {
            None
        } else {
            Some(desc_str)
        };

        let bounds = if info.width > 0 && info.height > 0 {
            Some(UnifiedBounds {
                x: info.x,
                y: info.y,
                width: info.width,
                height: info.height,
            })
        } else {
            None
        };

        let supported_patterns = patterns_for(&info, role);
        let is_interactive = role.is_interactive_role() || !supported_patterns.is_empty();

        // Walk children. Each `getAccessibleChildFromContext` call returns a
        // fresh `jobject`, which `build_node` stores.
        let mut children = Vec::new();
        let recurse = max_depth.is_none_or(|m| depth < m);
        if recurse {
            for i in 0..info.children_count {
                let child_ac = walk.call(|| {
                    let ac = unsafe {
                        (dll.get_accessible_child_from_context)(handle.vm_id, handle.ac, i)
                    };
                    (ac != 0).then_some(ac)
                })?;
                let Some(ac) = child_ac else {
                    continue;
                };
                let child_handle = JabHandle {
                    vm_id: handle.vm_id,
                    ac,
                };
                if let Some(child) =
                    self.build_node(walk, child_handle, depth + 1, max_depth, include_hidden)?
                {
                    children.push(child);
                }
            }
        }

        Ok(Some(UnifiedNode {
            ref_id: self.alloc_ref(),
            role,
            name,
            value: None,
            description,
            bounds,
            state,
            is_interactive,
            level: None,
            automation_id: None,
            class_name: if role_str.is_empty() {
                None
            } else {
                Some(role_str)
            },
            html_tag: None,
            url: None,
            children,
            source: NodeSource::Uia, // Tracked as UIA-family for now; see NodeSource note below.
            platform_handle: Some(handle_id),
            supported_patterns,
            generation: 0,
        }))
    }

    /// Click the middle of an element, where it is on the screen now.
    fn click_with_mouse(
        &self,
        handle: JabHandle,
        pattern: InteractionPattern,
    ) -> anyhow::Result<InteractionResult> {
        let mut info = AccessibleContextInfo::default();
        let ok =
            unsafe { (self.dll.get_accessible_context_info)(handle.vm_id, handle.ac, &mut info) };
        if ok == 0 {
            return Ok(InteractionResult::err(
                pattern,
                "getAccessibleContextInfo failed, so the element's place is not known",
            ));
        }
        Ok(
            match click_middle(info.x, info.y, info.width, info.height) {
                Ok(()) => InteractionResult::ok(pattern),
                Err(why) => InteractionResult::err(pattern, why),
            },
        )
    }

    fn interact(
        &self,
        platform_handle: u64,
        pattern: InteractionPattern,
        params: InteractionParams,
    ) -> anyhow::Result<InteractionResult> {
        let dll = &self.dll;
        let h = lock(&self.refs)
            .get(platform_handle)
            .ok_or_else(|| anyhow!("JAB handle {platform_handle} not found"))?;

        match pattern {
            InteractionPattern::Invoke | InteractionPattern::Toggle => {
                // Perform the action that is the click, else use the mouse.
                let mut actions = AccessibleActions::default();
                let got = unsafe { (dll.get_accessible_actions)(h.vm_id, h.ac, &mut actions) };
                let count = if got == 0 { 0 } else { actions.actions_count };
                let count = count.clamp(0, MAX_ACTION_INFO as i32) as usize;
                let names: Vec<String> = actions.action_info[..count]
                    .iter()
                    .map(|action| decode_utf16_z(&action.name))
                    .collect();

                let mut info = AccessibleContextInfo::default();
                let known =
                    unsafe { (dll.get_accessible_context_info)(h.vm_id, h.ac, &mut info) } != 0;
                let role = if known {
                    map_jab_role(&decode_utf16_z(&info.role_en_us))
                } else {
                    UnifiedRole::Unknown
                };
                let Some(picked) = click_action(&names, role) else {
                    return self.click_with_mouse(h, pattern);
                };

                let mut request = AccessibleActionsToDo {
                    actions_count: 1,
                    actions: unsafe { std::mem::zeroed() },
                };
                request.actions[0] = actions.action_info[picked];

                let mut failure: i32 = -1;
                let ok =
                    unsafe { (dll.do_accessible_actions)(h.vm_id, h.ac, &request, &mut failure) };
                if ok == 0 {
                    return Ok(InteractionResult::err(
                        pattern,
                        format!(
                            "doAccessibleActions failed at index {failure}. The action may have \
                             been performed all the same: one that opens a modal dialog does \
                             not return until the dialog closes."
                        ),
                    ));
                }
                Ok(InteractionResult::ok(pattern))
            }

            InteractionPattern::Value => {
                let text = match params {
                    InteractionParams::Text { value, .. } => value,
                    _ => bail!("Value pattern requires Text params"),
                };
                let wide = encode_utf16_z(&text);
                let ok = unsafe { (dll.set_text_contents)(h.vm_id, h.ac, wide.as_ptr()) };
                if ok == 0 {
                    return Ok(InteractionResult::err(
                        pattern,
                        "setTextContents failed — element may not expose AccessibleEditableText",
                    ));
                }
                Ok(InteractionResult::ok(pattern))
            }

            InteractionPattern::CoordinateClick => self.click_with_mouse(h, pattern),

            // The following patterns have JAB mappings but require more ABI
            // plumbing than Phase 3 covers. Return a structured "not yet"
            // instead of panicking so spec authors see a clear error.
            InteractionPattern::ExpandCollapse
            | InteractionPattern::Selection
            | InteractionPattern::Scroll
            | InteractionPattern::RangeValue
            | InteractionPattern::Text => Ok(InteractionResult::err(
                pattern,
                format!(
                    "JAB {pattern:?} not implemented in Phase 3 — see plan \
                     scout-2026-04-16-native-accessibility-expansion.md"
                ),
            )),
        }
    }

    fn supported_patterns(&self, platform_handle: u64) -> Vec<InteractionPattern> {
        let Some(h) = lock(&self.refs).get(platform_handle) else {
            return vec![];
        };
        let mut info = AccessibleContextInfo::default();
        let ok = unsafe { (self.dll.get_accessible_context_info)(h.vm_id, h.ac, &mut info) };
        if ok == 0 {
            return vec![];
        }
        let role_str = decode_utf16_z(&info.role_en_us);
        let role = map_jab_role(&role_str);
        patterns_for(&info, role)
    }
}

impl Drop for JabConnection {
    fn drop(&mut self) {
        let all = lock(&self.refs).take_all();
        release_in_background(self.dll.clone(), self.window, all);
    }
}

// Note on `NodeSource`: the enum is (Uia, Atspi, Ax, Fused). Adding a `Jab`
// variant would ripple through the serialized snapshot schema and the Python
// side's fusion routing — a larger change than Phase 3 wants. We therefore tag
// JAB-sourced nodes as `NodeSource::Uia` (same platform family) and let
// `AccessibilityManager::backend_name()` distinguish the two at a higher layer.

#[async_trait]
impl PlatformAdapter for JabAdapter {
    fn backend_name(&self) -> &'static str {
        "jab"
    }

    async fn connect(&mut self, target: ConnectionTarget, _timeout_ms: u64) -> anyhow::Result<()> {
        // If the caller goes away meanwhile, the result is dropped, and with
        // it the Java reference.
        loop {
            let target = target.clone();
            let (opened, is_new) = run_alone(&JAB_CALLS, move || {
                (JabConnection::open(target), JabDll::is_new())
            })
            .await?;
            match opened {
                Ok(connection) => {
                    self.connection = Some(Arc::new(connection));
                    return Ok(());
                }
                Err(e) if is_new => debug!("Trying the Java window again: {e:#}"),
                Err(e) => return Err(e),
            }
            tokio::time::sleep(RETRY_PAUSE).await;
        }
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.connection = None;
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connection.is_some()
    }

    async fn capture_tree(
        &self,
        max_depth: Option<u32>,
        include_hidden: bool,
    ) -> anyhow::Result<UnifiedNode> {
        let connection = self.connection()?;
        run_walk(&JAB_CALLS, WALK_LIMITS, move |walk| {
            connection.capture_tree(walk, max_depth, include_hidden)
        })
        .await?
    }

    async fn subscribe_events(&self) -> anyhow::Result<Option<mpsc::Receiver<A11yEvent>>> {
        // JAB event subscription requires a C callback per event kind.
        // Deferred to a Phase 3 follow-up.
        Ok(None)
    }

    async fn interact(
        &self,
        platform_handle: u64,
        pattern: InteractionPattern,
        params: InteractionParams,
    ) -> anyhow::Result<InteractionResult> {
        let connection = self.connection()?;
        run_alone(&JAB_CALLS, move || {
            connection.interact(platform_handle, pattern, params)
        })
        .await?
    }

    async fn supported_patterns(&self, platform_handle: u64) -> Vec<InteractionPattern> {
        let Ok(connection) = self.connection() else {
            return vec![];
        };
        run_alone(&JAB_CALLS, move || {
            connection.supported_patterns(platform_handle)
        })
        .await
        .unwrap_or_default()
    }
}

// Suppress unused-import warnings for Windows FFI items that are only used
// behind `unsafe` blocks the compiler can't always see.
#[allow(dead_code)]
fn _touch_pcwstr(_: PCWSTR, _: PathBuf, _: *const c_void) {}

// ---------------------------------------------------------------------------
// Tests — pure-Rust helpers only; anything that touches the DLL is skipped
// when JAB isn't installed on the build machine.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_mapping_covers_common_swing_widgets() {
        assert_eq!(map_jab_role("push button"), UnifiedRole::Button);
        assert_eq!(map_jab_role("check box"), UnifiedRole::Checkbox);
        assert_eq!(map_jab_role("radio button"), UnifiedRole::Radio);
        assert_eq!(map_jab_role("combo box"), UnifiedRole::Combobox);
        assert_eq!(map_jab_role("text"), UnifiedRole::Edit);
        assert_eq!(map_jab_role("label"), UnifiedRole::StaticText);
        assert_eq!(map_jab_role("tabbed pane"), UnifiedRole::Tablist);
        assert_eq!(map_jab_role("tree"), UnifiedRole::Tree);
        assert_eq!(map_jab_role("tree node"), UnifiedRole::Treeitem);
        assert_eq!(map_jab_role("frame"), UnifiedRole::Window);
        assert_eq!(map_jab_role("dialog"), UnifiedRole::Dialog);
        // Case-insensitive + whitespace trimmed
        assert_eq!(map_jab_role("  PUSH BUTTON  "), UnifiedRole::Button);
        // Fallback
        assert_eq!(map_jab_role("hyperjump"), UnifiedRole::Unknown);
    }

    #[test]
    fn only_an_action_that_is_the_click_is_picked() {
        let pick = |names: &[&str], role| {
            let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            click_action(&names, role)
        };
        assert_eq!(pick(&["Click"], UnifiedRole::Button), Some(0));
        assert_eq!(pick(&["klicken"], UnifiedRole::Button), Some(0));
        assert_eq!(
            pick(&["toggle expand", "click"], UnifiedRole::Treeitem),
            Some(1)
        );
        // The mouse clicks these.
        assert_eq!(pick(&["toggle expand"], UnifiedRole::Treeitem), None);
        assert_eq!(pick(&["cut", "paste"], UnifiedRole::Edit), None);
        assert_eq!(pick(&["increment", "decrement"], UnifiedRole::Button), None);
        assert_eq!(pick(&[], UnifiedRole::Treeitem), None);
    }

    #[test]
    fn state_parsing_tracks_checkable_and_expandable_tristate() {
        let s = parse_jab_states("focusable,enabled,visible,showing,checkable,checked");
        assert!(s.is_focusable);
        assert!(!s.is_disabled);
        assert_eq!(s.is_checked, TriBool::True);

        let s = parse_jab_states("focusable,visible,showing,expandable,collapsed");
        assert_eq!(s.is_expanded, TriBool::False);

        let s = parse_jab_states("unavailable,invisible");
        assert!(s.is_disabled);
        assert!(s.is_hidden);

        let s = parse_jab_states("selectable,selected,modal");
        assert_eq!(s.is_selected, TriBool::True);
        assert!(s.is_modal);

        // Elements with no checkable/selectable flag should stay NotApplicable.
        let s = parse_jab_states("focusable,visible,showing");
        assert_eq!(s.is_checked, TriBool::NotApplicable);
        assert_eq!(s.is_selected, TriBool::NotApplicable);
        assert_eq!(s.is_expanded, TriBool::NotApplicable);
    }

    #[test]
    fn utf16_roundtrip() {
        let encoded = encode_utf16_z("Hello");
        assert_eq!(encoded.last(), Some(&0));
        // Decoder should stop at NUL and match the original.
        let decoded = decode_utf16_z(&encoded);
        assert_eq!(decoded, "Hello");
    }

    #[test]
    fn patterns_for_edit_field_includes_value() {
        let info = AccessibleContextInfo {
            accessible_text: 1,
            accessible_component: 1,
            ..Default::default()
        };
        let p = patterns_for(&info, UnifiedRole::Edit);
        assert!(p.contains(&InteractionPattern::Value));
        assert!(p.contains(&InteractionPattern::CoordinateClick));
    }
}
